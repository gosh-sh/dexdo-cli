#[tokio::test]
async fn issue_2299_initial_audit_retains_replenishment_lock_and_paid_service() {
    // None is an empty history; Some(false/true) is an active/terminal unknown fill.
    for terminal_unknown in [None, Some(false), Some(true)] {
        let pool = issue_1057_pool(8).await;
        let buyer = Arc::new(LocalNote::generate());
        let mut backend = PoolTestBackend::new(
            Arc::new(Mutex::new(Vec::new())),
            format!("0:{}", "4".repeat(64)),
            8,
            8,
            true,
            1,
        );
        backend.signing_note = Some(
            pool.seller
                .signing_note_handle(pool.parent.as_ref())
                .clone(),
        );
        backend.buyer_pubkey = buyer.pubkey();
        backend.opened.store(true, Ordering::Relaxed);
        backend.probe_accepted.store(true, Ordering::Relaxed);
        backend.clock_started = Some(tokio::time::Instant::now());
        backend
            .unknown_fill_survives_parent
            .store(true, Ordering::Relaxed);
        let backend = Arc::new(backend);
        let mut deal = pool.deal.clone();
        deal.chain = backend.clone();
        deal.cfg.token_contract = backend.token_contract.clone();
        deal.cfg.mock_token_count = 1;
        deal.cfg.all_or_none = true;
        deal.watch.cursor_path = pool.root.path().join("initial-audit.cursor.json");
        dexdo::seller::poll_match_and_maybe_open(
            &pool.seller,
            backend.as_ref(),
            &deal.cfg,
            &deal.watch.cursor_path,
        )
        .await
        .unwrap()
        .unwrap();
        pool.seller.state.unregister_stream(&backend.token_contract);
        backend.owner_fill_polls.store(0, Ordering::Relaxed);
        backend.owner_fills.lock().unwrap().clear();
        let unknown = format!("0:{}", "9".repeat(64));
        if let Some(terminal) = terminal_unknown {
            backend.owner_fills.lock().unwrap().push((
                2,
                MatchedFill {
                    order_id: 2299,
                    token_contract: unknown.clone(),
                    ticks: 2,
                    price_per_tick: u128::from(backend.price_per_tick),
                },
            ));
            if terminal {
                backend.mark_owner_fill_terminal(&unknown);
            }
        }
        let history = Arc::new(tokio::sync::Semaphore::new(0));
        *backend.owner_fill_gate.lock().unwrap() = Some(history.clone());
        backend.fill_failures.store(1, Ordering::Relaxed);
        let delivery = pool.seller.state.delivery(&backend.token_contract);
        let pool_dir = seller_pool_dir(Some(pool.root.path()), &pool.note_addr).unwrap();
        let lock = acquire_seller_pool_lock(&pool_dir).unwrap();
        let mut market = issue_1057_market(
            pool.frame_model.into(),
            deal.nonce,
            backend.price_per_tick,
            8,
            &pool.note_addr,
            backend.clone(),
        )
        .0;
        market.all_or_none = true;
        let market_path = pool.root.path().join("market.json");
        let handoff_path = pool.root.path().join("handoff.json");
        let runtime = pool_test_policy(1);
        let provision = |_: String, _: String, _: u64, _: u64, _: u64| {
            futures::future::ready(Err(anyhow::anyhow!("no new provision")))
        };
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let shutdown = async {
            let _ = stopped.await;
        }
        .fuse();
        tokio::pin!(shutdown);
        let run = super::seller_replenish::run(
            &pool.seller,
            pool.context(),
            &runtime,
            vec![deal],
            vec![],
            provision,
            super::seller_replenish::Handoff {
                path: handoff_path.clone(),
                market_path: &market_path,
                market,
                lock,
                mock_token_count: 1,
                hold_initial_market: false,
            },
            async |_: &dexdo_core::MarketManifest| Err(anyhow::anyhow!("no activation")),
            shutdown.as_mut(),
        );
        tokio::pin!(run);
        let served = async {
            while backend.owner_fill_polls.load(Ordering::Relaxed) == 0
                || Arc::strong_count(&delivery.count) <= 2
            {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            let handover = dexdo_core::Handover {
                endpoint: format!("https://{}", pool.gateway),
                tls_fingerprint: pool.seller.tls_fingerprint.clone(),
            };
            assert_eq!(
                dexdo::buyer::Buyer::from_note(buyer)
                    .connect_and_stream(&handover, &backend.token_contract, "mock", 1)
                    .await
                    .unwrap()
                    .received,
                1
            );
        };
        tokio::select! { result = &mut run => panic!("initial history blocked paid service: {result:?}"), result = tokio::time::timeout(DEFAULT_MATCH_POLL_INTERVAL * 2, served) => result.expect("paid service must not wait for initial history") }
        assert_eq!(backend.unknown_fill_reads.load(Ordering::Relaxed), 0);
        *backend.terminal_settlement.lock().unwrap() =
            Some(dexdo_core::DealTerminalSettlement::StreamStopped {
                to_seller: 0,
                refund_to_buyer: 0,
            });
        backend.exists.store(false, Ordering::Relaxed);
        tokio::time::pause();
        let wait = SELLER_TERMINAL_RECEIPT_TIMEOUT + DEFAULT_MATCH_POLL_INTERVAL * 2;
        tokio::select! { result = &mut run => panic!("unread initial history ended replenishment: {result:?}"), _ = tokio::time::sleep(wait) => {} }
        assert!(
            !handoff_path.exists(),
            "unread initial history must not emit replenishment Idle"
        );
        assert!(
            acquire_seller_pool_lock(&pool_dir).is_err(),
            "note lock must remain held"
        );
        // A failed initial history read does not complete the audit.
        history.add_permits(1);
        tokio::select! {
            result = &mut run => panic!("failed initial history ended replenishment: {result:?}"),
            _ = async { while backend.owner_fill_polls.load(Ordering::Relaxed) < 2 { tokio::time::sleep(DEFAULT_MATCH_POLL_INTERVAL).await; } } => {}
        }
        assert!(!handoff_path.exists());
        assert!(acquire_seller_pool_lock(&pool_dir).is_err());
        history.add_permits(1);
        if terminal_unknown == Some(false) {
            let error = tokio::time::timeout(wait, &mut run)
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<dexdo_core::DexdoError>()
                    .unwrap()
                    .code(),
                dexdo_core::error_codes::E_POOL_UNKNOWN_OWNER_FILL.code()
            );
            let handoff: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&handoff_path).unwrap()).unwrap();
            assert_eq!(handoff["phase"], "failed");
        } else {
            tokio::select! {
                result = &mut run => panic!("replenishment must wait after proven Idle: {result:?}"),
                result = tokio::time::timeout(wait, async {
                    while !handoff_path.exists() { tokio::time::sleep(DEFAULT_MATCH_POLL_INTERVAL).await; }
                }) => result.unwrap(),
            }
            let handoff: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&handoff_path).unwrap()).unwrap();
            assert_eq!(handoff["phase"], "idle");
            drop(
                acquire_seller_pool_lock(&pool_dir)
                    .expect("successful empty/terminal audit releases the note"),
            );
            stop.send(()).unwrap();
            tokio::time::timeout(wait, &mut run).await.unwrap().unwrap();
        }
        assert!(!pool.seller.server_task.is_finished());
        pool.seller.server_task.abort();
        tokio::time::resume();
    }
}

#[tokio::test]
async fn issue_2299_initial_audit_covers_every_book_when_known_deals_are_terminal() {
    for delayed in [false, true] {
        let pool = issue_1057_pool(8).await;
        pool.parent.exists.store(false, Ordering::Relaxed);
        pool.parent.owner_fills.lock().unwrap().clear();
        pool.parent.owner_fill_polls.store(0, Ordering::Relaxed);
        let second = Arc::new(PoolTestBackend::new(
            Arc::new(Mutex::new(Vec::new())),
            format!("0:{}", "5".repeat(64)),
            8,
            8,
            true,
            1,
        ));
        let mut second_deal = pool.deal.clone();
        second_deal.chain = second.clone();
        second_deal.nonce += 1;
        second_deal.cfg.token_contract = second.token_contract.clone();
        second_deal.watch.cursor_path = pool.root.path().join("other-book.cursor.json");
        let market = issue_1057_market(
            "other-book".into(),
            second_deal.nonce,
            second.price_per_tick,
            8,
            &pool.note_addr,
            second.clone(),
        )
        .0;
        second_deal.market = Some(market);
        dexdo::seller::poll_match_and_maybe_open(
            &pool.seller,
            second.as_ref(),
            &second_deal.cfg,
            &second_deal.watch.cursor_path,
        )
        .await
        .unwrap()
        .unwrap();
        second.exists.store(false, Ordering::Relaxed);
        second
            .unknown_fill_survives_parent
            .store(true, Ordering::Relaxed);
        second.owner_fills.lock().unwrap().clear();
        let unknown = format!("0:{}", "9".repeat(64));
        second.owner_fills.lock().unwrap().push((
            2,
            MatchedFill {
                order_id: 2299,
                token_contract: unknown,
                ticks: 2,
                price_per_tick: u128::from(second.price_per_tick),
            },
        ));
        second.owner_fill_polls.store(0, Ordering::Relaxed);
        let history = Arc::new(tokio::sync::Semaphore::new(0));
        if delayed {
            *second.owner_fill_gate.lock().unwrap() = Some(history.clone());
        }
        let runtime = pool_test_policy(2);
        let policy = SellerStartupPolicy {
            runtime: &runtime,
            retained_deals: 2,
            owns_gateway: false,
        };
        let shutdown = std::future::pending::<()>().fuse();
        tokio::pin!(shutdown);
        let mut provision = |_: String, _: String, _: u64, _: u64, _: u64| {
            futures::future::ready(Err(anyhow::anyhow!("no residual capacity")))
        };
        let mut requested = false;
        let mut run = Box::pin(run_seller_pool(
            &pool.seller,
            vec![pool.deal.clone(), second_deal],
            pool.context(),
            &policy,
            &mut provision,
            shutdown.as_mut(),
            &mut requested,
        ));
        tokio::time::pause();
        if delayed {
            tokio::select! { result = &mut run => panic!("one book completed an unaudited second book: {result:?}"), _ = tokio::time::sleep(DEFAULT_MATCH_POLL_INTERVAL * 2) => {} }
            assert!(pool.parent.owner_fill_polls.load(Ordering::Relaxed) >= 2);
            assert_eq!(second.owner_fill_polls.load(Ordering::Relaxed), 1);
            assert_eq!(second.unknown_fill_reads.load(Ordering::Relaxed), 0);
            history.add_permits(1);
        }
        let error = tokio::time::timeout(DEFAULT_MATCH_POLL_INTERVAL * 2, &mut run)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<dexdo_core::DexdoError>()
                .unwrap()
                .code(),
            dexdo_core::error_codes::E_POOL_UNKNOWN_OWNER_FILL.code()
        );
        drop(run);
        assert!(!requested);
        pool.seller.server_task.abort();
        tokio::time::resume();
    }
}

#[tokio::test]
async fn issue_2299_initial_audit_does_not_delay_operator_shutdown() {
    let pool = issue_1057_pool(8).await;
    pool.parent.exists.store(false, Ordering::Relaxed);
    let history = Arc::new(tokio::sync::Semaphore::new(0));
    *pool.parent.owner_fill_gate.lock().unwrap() = Some(history.clone());
    let runtime = pool_test_policy(1);
    let policy = SellerStartupPolicy {
        runtime: &runtime,
        retained_deals: 1,
        owns_gateway: false,
    };
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let shutdown = async {
        let _ = stopped.await;
    }
    .fuse();
    tokio::pin!(shutdown);
    let mut provision = |_: String, _: String, _: u64, _: u64, _: u64| {
        futures::future::ready(Err(anyhow::anyhow!("no provision")))
    };
    let mut requested = false;
    let mut run = Box::pin(run_seller_pool(
        &pool.seller,
        vec![pool.deal.clone()],
        pool.context(),
        &policy,
        &mut provision,
        shutdown.as_mut(),
        &mut requested,
    ));
    tokio::select! {
        result = &mut run => panic!("pool exited before initial history/shutdown: {result:?}"),
        _ = async { while pool.parent.owner_fill_polls.load(Ordering::Relaxed) == 0 { tokio::task::yield_now().await; } } => {}
    }
    stop.send(()).unwrap();
    tokio::time::timeout(DEFAULT_MATCH_POLL_INTERVAL, &mut run)
        .await
        .unwrap()
        .unwrap();
    drop(run);
    assert!(requested);
    assert_eq!(history.available_permits(), 0);
    assert!(!pool.seller.server_task.is_finished());
    pool.seller.server_task.abort();
}
