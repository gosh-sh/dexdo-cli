// Exercise the actual pool, TLS gateway, accepted provider usage and claim observer together.
#[tokio::test]
async fn issue_2294_two_deals_recover_without_losing_auth_among_healthy_peers() {
    async fn request(
        buyer: &dexdo::buyer::Buyer,
        handover: &dexdo_core::Handover,
        tc: &TokenContract,
    ) -> u64 {
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            buyer.connect_and_stream(handover, tc, "mock", 1),
        )
        .await
        .expect("the same paid route must answer an authenticated request")
        .expect("the original buyer must remain authorized on its TokenContract");
        assert_eq!(response.received, 1);
        let usage = response.usage.non_cached_tokens();
        assert!(usage > 0);
        usage
    }

    async fn advance_until(description: &str, ready: impl Fn() -> bool) {
        // Network exchanges run with real time; only mock-chain scheduling is accelerated.
        tokio::time::pause();
        tokio::time::timeout(dexdo_core::params::MATCH_OPEN_TIMEOUT, async {
            while !ready() {
                tokio::time::sleep(
                    dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval,
                )
                .await;
            }
        })
        .await
        .expect(description);
        tokio::time::resume();
    }

    let root = tempfile::tempdir().unwrap();
    let seller_note = Arc::new(LocalNote::generate());
    let owner_fills = Arc::new(Mutex::new(Vec::new()));
    let mut buyers = Vec::new();
    let mut backends = Vec::new();
    for (index, digit) in ['4', '5', '6'].into_iter().enumerate() {
        let buyer_note = Arc::new(LocalNote::generate());
        let tc = format!("0:{}", digit.to_string().repeat(64));
        let mut backend =
            PoolTestBackend::new(owner_fills.clone(), tc, 8, 8, true, (index + 1) as i64);
        backend.buyer_pubkey = buyer_note.pubkey();
        backend.signing_note = Some(seller_note.clone());
        backend.clock_started = Some(tokio::time::Instant::now());
        backend.opened.store(true, Ordering::Relaxed);
        backend.probe_accepted.store(true, Ordering::Relaxed);
        if index < 2 {
            // Keep failing until the scenario explicitly restores this deal's dependency.
            backend.clock_failures.store(u64::MAX, Ordering::Relaxed);
        }
        buyers.push(dexdo::buyer::Buyer::from_note(buyer_note));
        backends.push(Arc::new(backend));
    }
    let seller = dexdo::seller::start_gateway_with_note(
        "127.0.0.1:0".parse().unwrap(),
        dexdo::seller::UpstreamConfig::Mock,
        seller_note,
    )
    .await
    .unwrap();
    let gateway = seller.listen_addr.to_string();
    let handover = dexdo_core::Handover {
        endpoint: format!("https://{gateway}"),
        tls_fingerprint: seller.tls_fingerprint.clone(),
    };
    let deals = backends
        .iter()
        .enumerate()
        .map(|(index, backend)| SellerPoolDeal {
            chain: backend.clone(),
            cfg: SellerConfig {
                token_contract: backend.token_contract.clone(),
                price_per_tick: backend.price_per_tick,
                max_ticks: 8,
                subscription: false,
                all_or_none: false,
                gateway_advertise: gateway.clone(),
                mock_token_count: 1,
            },
            watch: dexdo::seller::SellerMatchWatchConfig {
                cursor_path: root.path().join(format!("paid-{index}.cursor.json")),
                poll_interval: dexdo_core::params::ClaimConfirmationParams::canonical()
                    .poll_interval,
            },
            upstream: dexdo::seller::UpstreamConfig::Mock,
            nonce: (index + 1) as u64,
            market: None,
        })
        .collect();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown = async {
        let _ = stop_rx.await;
    }
    .fuse();
    tokio::pin!(shutdown);
    let mut provision = |_: String, _: String, _: u64, _: u64, _: u64| {
        futures::future::ready(Err(anyhow::anyhow!(
            "paid recovery must not provision another deal"
        )))
    };
    let policy = pool_test_policy(3);
    let note_addr = format!("0:{}", "a".repeat(64));
    let context = SellerPoolContext {
        deals_dir: Some(root.path()),
        contracts: std::path::Path::new("unused.json"),
        note_addr: &note_addr,
        frame_model: "mock",
        gateway_advertise: &gateway,
        advertise_probe: dexdo::seller::liveness::AdvertiseProbePolicy::default(),
    };
    let mut stopped = false;
    let pool = run_seller_pool(
        &seller,
        deals,
        context,
        &policy,
        &mut provision,
        shutdown.as_mut(),
        &mut stopped,
    );
    let scenario = async {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while backends.iter().any(|backend| {
                seller
                    .state
                    .delivery(&backend.token_contract)
                    .count
                    .load(Ordering::Acquire)
                    < dexdo_core::TICK_SIZE as u64
            }) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all three funded routes must be restored");
        let retained = backends
            .iter()
            .map(|backend| seller.state.delivery(&backend.token_contract))
            .collect::<Vec<_>>();
        let mut expected = [dexdo_core::TICK_SIZE as u64; 3];
        for index in 0..3 {
            expected[index] +=
                request(&buyers[index], &handover, &backends[index].token_contract).await;
        }
        advance_until(
            "both unavailable drivers must stay alive while the healthy deal claims",
            || {
                backends[..2]
                    .iter()
                    .all(|backend| backend.clock_failures.load(Ordering::Relaxed) < u64::MAX)
                    && backends[2].claimed.load(Ordering::Relaxed) == expected[2]
            },
        )
        .await;
        for index in 0..2 {
            let error = buyers[index]
                .connect_and_stream(&handover, &backends[index].token_contract, "mock", 1)
                .await
                .expect_err("an affected deal must pause delivery without losing its buyer key");
            assert!(
                format!("{error:#}").contains("SELLER_CHAIN_UNAVAILABLE"),
                "{error:#}"
            );
            assert_eq!(backends[index].claimed.load(Ordering::Relaxed), 0);
        }
        expected[2] += request(&buyers[2], &handover, &backends[2].token_contract).await;

        // Recover A first: B must remain paused, and C must still serve on its original route.
        backends[0].clock_failures.store(0, Ordering::Relaxed);
        advance_until("the first deal must resume its cumulative claim", || {
            backends[0].claimed.load(Ordering::Relaxed) == expected[0]
        })
        .await;
        expected[0] += request(&buyers[0], &handover, &backends[0].token_contract).await;
        let error = buyers[1]
            .connect_and_stream(&handover, &backends[1].token_contract, "mock", 1)
            .await
            .expect_err("recovering A must not resume B's unavailable dependency");
        assert!(
            format!("{error:#}").contains("SELLER_CHAIN_UNAVAILABLE"),
            "{error:#}"
        );
        assert!(backends[1].clock_failures.load(Ordering::Relaxed) > 0);
        expected[2] += request(&buyers[2], &handover, &backends[2].token_contract).await;

        backends[1].clock_failures.store(0, Ordering::Relaxed);
        advance_until(
            "the second deal must resume its own cumulative claim",
            || backends[1].claimed.load(Ordering::Relaxed) == expected[1],
        )
        .await;
        let foreign = buyers[0]
            .connect_and_stream(&handover, &backends[1].token_contract, "mock", 1)
            .await
            .expect_err("recovery must not authorize a neighboring deal's buyer");
        assert!(
            format!("{foreign:#}").contains("challenge-response failed"),
            "{foreign:#}"
        );
        for index in 0..3 {
            expected[index] +=
                request(&buyers[index], &handover, &backends[index].token_contract).await;
        }
        advance_until(
            "accepted usage must be claimed exactly on the original three TCs",
            || {
                backends.iter().enumerate().all(|(index, backend)| {
                    backend.claimed.load(Ordering::Relaxed) == expected[index]
                })
            },
        )
        .await;
        for (index, backend) in backends.iter().enumerate() {
            let delivery = seller.state.delivery(&backend.token_contract);
            assert!(Arc::ptr_eq(&retained[index].count, &delivery.count));
            assert_eq!(delivery.count.load(Ordering::Acquire), expected[index]);
            assert_eq!(backend.clock_failures.load(Ordering::Relaxed), 0);
            assert_eq!(backend.post_calls.load(Ordering::Relaxed), 0);
            assert_eq!(backend.open_calls.load(Ordering::Relaxed), 0);
            assert_eq!(backend.seller_stop_calls.load(Ordering::Relaxed), 0);
            assert_eq!(backend.buyer_stop_calls.load(Ordering::Relaxed), 0);
        }
        stop_tx.send(()).unwrap();
    };
    let (outcome, ()) = tokio::join!(pool, scenario);
    outcome.expect("recovering individual deals must not leave a deferred pool error");
    assert!(stopped);
}

#[tokio::test]
async fn issue_2294_paid_pool_recovers_clock_and_background_reads_on_the_same_deal() {
    let root = tempfile::tempdir().unwrap();
    let seller_note = Arc::new(LocalNote::generate());
    let buyer_note = Arc::new(LocalNote::generate());
    let tc = format!("0:{}", "e".repeat(64));
    let note_addr = format!("0:{}", "a".repeat(64));
    let mut fixture =
        PoolTestBackend::new(Arc::new(Mutex::new(Vec::new())), tc.clone(), 8, 8, true, 1);
    fixture.buyer_pubkey = buyer_note.pubkey();
    fixture.signing_note = Some(seller_note.clone());
    fixture.clock_started = Some(tokio::time::Instant::now());
    fixture.clock_failures.store(3, Ordering::Relaxed);
    fixture.fill_failures.store(2, Ordering::Relaxed);
    fixture.opened.store(true, Ordering::Relaxed);
    fixture.probe_accepted.store(true, Ordering::Relaxed);
    let backend = Arc::new(fixture);
    let seller = dexdo::seller::start_gateway_with_note(
        "127.0.0.1:0".parse().unwrap(),
        dexdo::seller::UpstreamConfig::Mock,
        seller_note,
    )
    .await
    .unwrap();
    let gateway = seller.listen_addr.to_string();
    let handover = dexdo_core::Handover {
        endpoint: format!("https://{gateway}"),
        tls_fingerprint: seller.tls_fingerprint.clone(),
    };
    let deal = SellerPoolDeal {
        chain: backend.clone(),
        cfg: SellerConfig {
            token_contract: tc.clone(),
            price_per_tick: backend.price_per_tick,
            max_ticks: 8,
            subscription: false,
            all_or_none: false,
            gateway_advertise: gateway.clone(),
            mock_token_count: 1,
        },
        watch: dexdo::seller::SellerMatchWatchConfig {
            cursor_path: root.path().join("paid.cursor.json"),
            poll_interval: dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval,
        },
        upstream: dexdo::seller::UpstreamConfig::Mock,
        nonce: 1,
        market: None,
    };
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown = async {
        let _ = stop_rx.await;
    }
    .fuse();
    tokio::pin!(shutdown);
    let mut provision = |_: String, _: String, _: u64, _: u64, _: u64| {
        futures::future::ready(Err(anyhow::anyhow!(
            "recovery must not provision another TokenContract"
        )))
    };
    let policy = pool_test_policy(1);
    let context = SellerPoolContext {
        deals_dir: Some(root.path()),
        contracts: std::path::Path::new("unused.json"),
        note_addr: &note_addr,
        frame_model: "mock",
        gateway_advertise: &gateway,
        advertise_probe: dexdo::seller::liveness::AdvertiseProbePolicy::default(),
    };
    let mut stopped = false;
    let pool = run_seller_pool(
        &seller,
        vec![deal],
        context,
        &policy,
        &mut provision,
        shutdown.as_mut(),
        &mut stopped,
    );
    let scenario = async {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let state = backend.deal_state(&tc).await.unwrap().unwrap();
                if seller.state.reconcile_ordinary_capacity(&tc, state).is_ok() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the already opened buyer must be restored");
        let buyer = dexdo::buyer::Buyer::from_note(buyer_note);
        // One large input and one output crosses the real canonical tick without millions of frames.
        let input = "a ".repeat(dexdo_core::TICK_SIZE as usize);
        let body = serde_json::to_vec(&serde_json::json!({"model":"mock", "messages":[{"role":"user","content":input}], "max_tokens":1, "stream":true})).unwrap();
        let response = buyer
            .exchange(
                &handover,
                &tc,
                dexdo::api_format::ApiFormat::ChatCompletions,
                body,
                dexdo_core::TICK_SIZE as u64 + 1,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            response.usage.non_cached_tokens(),
            dexdo_core::TICK_SIZE as u64 + 1
        );
        tokio::time::pause();
        tokio::time::timeout(dexdo_core::params::MATCH_OPEN_TIMEOUT, async {
            while backend.claimed.load(Ordering::Relaxed) < 2 * dexdo_core::TICK_SIZE as u64 + 1 {
                tokio::time::sleep(
                    dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval,
                )
                .await;
            }
        })
        .await
        .expect("the paid pool must recover its clock and keep the original claim driver");
        tokio::time::resume();
        let next = buyer
            .connect_and_stream(&handover, &tc, "mock", 1)
            .await
            .unwrap();
        assert_eq!(next.received, 1);
        assert_eq!(backend.clock_failures.load(Ordering::Relaxed), 0);
        assert_eq!(backend.fill_failures.load(Ordering::Relaxed), 0);
        assert_eq!(backend.post_calls.load(Ordering::Relaxed), 0);
        assert_eq!(backend.open_calls.load(Ordering::Relaxed), 0);
        assert_eq!(backend.seller_stop_calls.load(Ordering::Relaxed), 0);
        assert_eq!(backend.buyer_stop_calls.load(Ordering::Relaxed), 0);
        stop_tx.send(()).unwrap();
    };
    let (outcome, ()) = tokio::join!(pool, scenario);
    outcome.expect("recovered background failures must not become a stale process error");
}

#[tokio::test]
async fn issue_2294_terminal_read_failure_retains_the_completed_driver_without_restarting_it() {
    for failed_driver in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let mut seller = dexdo::seller::start_gateway_with_note_and_deals_dir(
            "127.0.0.1:0".parse().unwrap(),
            dexdo::seller::UpstreamConfig::Mock,
            Arc::new(LocalNote::generate()),
            root.path().to_path_buf(),
        )
        .await
        .unwrap();
        let tc = format!("0:{}", "d".repeat(64));
        let backend = Arc::new(PoolTestBackend::new(
            Arc::new(Mutex::new(Vec::new())),
            tc.clone(),
            8,
            8,
            true,
            1,
        ));
        backend.opened.store(true, Ordering::Relaxed);
        backend.probe_accepted.store(true, Ordering::Relaxed);
        let mut snapshot = backend.deal_snapshot(&tc).await.unwrap().unwrap();
        snapshot.state.tokens_final = dexdo_core::TICK_SIZE;
        snapshot.state.tokens_pending = dexdo_core::TICK_SIZE;
        snapshot.subscription.tokens_paid = dexdo_core::TICK_SIZE;
        seller
            .state
            .register_stream(
                &tc,
                backend.buyer_pubkey.clone(),
                1,
                snapshot.state,
                snapshot.subscription,
            )
            .unwrap();
        let retained_delivery = seller.state.delivery(&tc);
        let original = if failed_driver {
            Err(ChainError::Contract("late getter after terminal".into()))
        } else {
            Ok(dexdo_core::TICK_SIZE)
        };
        backend
            .state_read_failure
            .store(!failed_driver, Ordering::Relaxed);
        backend
            .terminal_read_failure
            .store(failed_driver, Ordering::Relaxed);
        let mut receipts = JoinSet::new();
        let mut first_error = None;
        let pending = record_advance_result_for_test(
            &seller,
            Ok((
                tc.clone(),
                backend.clone(),
                seller.state.delivery(&tc),
                true,
                original,
            )),
            &mut receipts,
            &pool_test_policy(4),
            &mut first_error,
        )
        .await
        .expect("read outage retains the completed driver result");
        assert!(Arc::ptr_eq(
            &retained_delivery.count,
            &seller.state.delivery(&tc).count
        ));
        assert!(first_error.is_none());
        assert!(receipts.is_empty());
        backend.state_read_failure.store(false, Ordering::Relaxed);
        backend
            .terminal_read_failure
            .store(false, Ordering::Relaxed);
        backend.exists.store(false, Ordering::Relaxed);
        *backend.terminal_settlement.lock().unwrap() =
            Some(dexdo_core::DealTerminalSettlement::StreamStopped {
                to_seller: 1,
                refund_to_buyer: 2,
            });
        assert!(record_advance_result_for_test(
            &seller,
            Ok(pending),
            &mut receipts,
            &pool_test_policy(4),
            &mut first_error
        )
        .await
        .is_none());
        assert!(first_error.is_none());
        assert!(!Arc::ptr_eq(
            &retained_delivery.count,
            &seller.state.delivery(&tc).count
        ));
        assert_eq!(backend.post_calls.load(Ordering::Relaxed), 0);
        assert_eq!(backend.open_calls.load(Ordering::Relaxed), 0);
        assert_eq!(backend.seller_stop_calls.load(Ordering::Relaxed), 0);
        assert_eq!(backend.buyer_stop_calls.load(Ordering::Relaxed), 0);
        receipts.abort_all();
        seller.server_task.abort();
        let _ = (&mut seller.server_task).await;
    }
}

#[tokio::test(start_paused = true)]
async fn issue_2294_handover_restore_survives_multiple_read_budgets_and_remains_cancellable() {
    let backend = PoolTestBackend::new(
        Arc::new(Mutex::new(Vec::new())),
        "0:restore".into(),
        8,
        8,
        true,
        1,
    );
    backend.opened.store(true, Ordering::Relaxed);
    let state = backend.deal_state(&backend.token_contract).await.unwrap();
    let attempts = AtomicU64::new(0);
    let saved = vec![1, 2, 3];
    let restored = read_open_seller_handover(
        &backend.token_contract,
        async || Ok(state),
        async || {
            if attempts.fetch_add(1, Ordering::Relaxed) < 3 {
                Err(anyhow::Error::new(ChainError::Transport(
                    dexdo_core::CHAIN_READ_EXHAUSTED_MESSAGE_PREFIX.into(),
                )))
            } else {
                Ok(Some(saved.clone()))
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(restored, Some(saved));
    assert_eq!(attempts.load(Ordering::Relaxed), 4);
    let stop = std::future::ready(());
    tokio::pin!(stop);
    let error = seller_startup_read(stop.as_mut(), std::future::pending::<Result<()>>())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("interrupted by shutdown"));
    assert_eq!(backend.open_calls.load(Ordering::Relaxed), 0);
    assert_eq!(backend.post_calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn issue_2294_review_pool_retains_probe_owner_after_confirmation_budget() {
    let root = tempfile::tempdir().unwrap();
    let seller_note = Arc::new(LocalNote::generate());
    let fills = Arc::new(Mutex::new(Vec::new()));
    let mut buyers = Vec::new();
    let mut backends = Vec::new();
    for index in 0..2 {
        let buyer_note = Arc::new(LocalNote::generate());
        let mut fixture = PoolTestBackend::new(
            fills.clone(),
            format!("0:{}", (index + 7).to_string().repeat(64)),
            8,
            8,
            true,
            index + 1,
        );
        fixture.buyer_pubkey = buyer_note.pubkey();
        fixture.signing_note = Some(seller_note.clone());
        fixture.clock_started = Some(tokio::time::Instant::now());
        fixture.opened.store(true, Ordering::Relaxed);
        fixture.probe_accepted.store(index != 0, Ordering::Relaxed);
        fixture.probe_confirmation_delay = index == 0;
        buyers.push(dexdo::buyer::Buyer::from_note(buyer_note));
        backends.push(Arc::new(fixture));
    }
    let seller = dexdo::seller::start_gateway_with_note(
        "127.0.0.1:0".parse().unwrap(),
        dexdo::seller::UpstreamConfig::Mock,
        seller_note,
    )
    .await
    .unwrap();
    let gateway = seller.listen_addr.to_string();
    let handover = dexdo_core::Handover {
        endpoint: format!("https://{gateway}"),
        tls_fingerprint: seller.tls_fingerprint.clone(),
    };
    let deals = backends
        .iter()
        .enumerate()
        .map(|(index, backend)| SellerPoolDeal {
            chain: backend.clone(),
            cfg: SellerConfig {
                token_contract: backend.token_contract.clone(),
                price_per_tick: backend.price_per_tick,
                max_ticks: 8,
                subscription: false,
                all_or_none: false,
                gateway_advertise: gateway.clone(),
                mock_token_count: 1,
            },
            watch: dexdo::seller::SellerMatchWatchConfig {
                cursor_path: root.path().join(format!("probe-{index}.cursor.json")),
                poll_interval: dexdo_core::params::DEFAULT_MATCH_POLL_INTERVAL,
            },
            upstream: dexdo::seller::UpstreamConfig::Mock,
            nonce: index as u64 + 1,
            market: None,
        })
        .collect();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown = async {
        let _ = stop_rx.await;
    }
    .fuse();
    tokio::pin!(shutdown);
    let mut provision = |_: String, _: String, _: u64, _: u64, _: u64| {
        futures::future::ready(Err(anyhow::anyhow!(
            "probe recovery cannot create another deal"
        )))
    };
    let policy = pool_test_policy(2);
    let note_addr = format!("0:{}", "a".repeat(64));
    let context = SellerPoolContext {
        deals_dir: Some(root.path()),
        contracts: std::path::Path::new("unused.json"),
        note_addr: &note_addr,
        frame_model: "mock",
        gateway_advertise: &gateway,
        advertise_probe: dexdo::seller::liveness::AdvertiseProbePolicy::default(),
    };
    let mut stopped = false;
    let pool = run_seller_pool(
        &seller,
        deals,
        context,
        &policy,
        &mut provision,
        shutdown.as_mut(),
        &mut stopped,
    );
    let scenario = async {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let nonce = vec![1; 32];
                seller
                    .state
                    .auth
                    .issue_challenge(&backends[0].token_contract, nonce.clone());
                let signature = buyers[0].note.sign(&dexdo::seller::auth::challenge_bytes(
                    &backends[0].token_contract,
                    &nonce,
                ));
                if seller.state.auth.verify_response(
                    &backends[0].token_contract,
                    &nonce,
                    &signature,
                ) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let retained = seller.state.delivery(&backends[0].token_contract);
        buyers[0]
            .connect_and_stream(&handover, &backends[0].token_contract, "mock", 1)
            .await
            .unwrap();
        tokio::time::pause();
        tokio::time::timeout(dexdo_core::params::MATCH_OPEN_TIMEOUT, async {
            while backends[0].probe_submits.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(
                    dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval,
                )
                .await;
            }
        })
        .await
        .unwrap();
        tokio::time::resume();
        assert!(!backends[0].probe_timeout_returned.load(Ordering::Relaxed));
        assert_eq!(
            buyers[1]
                .connect_and_stream(&handover, &backends[1].token_contract, "mock", 1)
                .await
                .unwrap()
                .received,
            1
        );
        tokio::time::pause();
        tokio::time::timeout(dexdo_core::params::MATCH_OPEN_TIMEOUT, async {
            while !backends[0].probe_accepted.load(Ordering::Relaxed) {
                tokio::time::sleep(
                    dexdo_core::params::ClaimConfirmationParams::canonical().poll_interval,
                )
                .await;
            }
        })
        .await
        .unwrap();
        tokio::time::resume();
        assert!(backends[0].probe_timeout_returned.load(Ordering::Relaxed));
        assert_eq!(backends[0].probe_false_reads.load(Ordering::Relaxed), 0);
        assert_eq!(
            buyers[0]
                .connect_and_stream(&handover, &backends[0].token_contract, "mock", 1)
                .await
                .unwrap()
                .received,
            1
        );
        assert_eq!(backends[0].probe_submits.load(Ordering::Relaxed), 1);
        assert!(Arc::ptr_eq(
            &retained.count,
            &seller.state.delivery(&backends[0].token_contract).count
        ));
        for backend in &backends {
            assert_eq!(backend.post_calls.load(Ordering::Relaxed), 0);
            assert_eq!(backend.open_calls.load(Ordering::Relaxed), 0);
            assert_eq!(backend.seller_stop_calls.load(Ordering::Relaxed), 0);
            assert_eq!(backend.buyer_stop_calls.load(Ordering::Relaxed), 0);
        }
        stop_tx.send(()).unwrap();
    };
    let (outcome, ()) = tokio::join!(pool, scenario);
    outcome.expect(
        "probe confirmation exhaustion must not leave a retired route or deferred pool error",
    );
}
