mod lineage_2208 {
    use super::*;

    struct Fixture {
        root: tempfile::TempDir,
        note: String,
        deals: Vec<SellerPoolDeal>,
        chains: Vec<Arc<PoolTestBackend>>,
    }

    impl Fixture {
        fn new(first_fill: u64, second_fill: u64, remaining: u64) -> Self {
            let mut fixture = Self {
                root: tempfile::tempdir().unwrap(),
                note: format!("0:{}", "a".repeat(64)),
                deals: Vec::new(),
                chains: Vec::new(),
            };
            let offered = [
                first_fill + second_fill + remaining,
                second_fill + remaining,
                remaining,
            ];
            for (index, matched) in [first_fill, second_fill, remaining].into_iter().enumerate() {
                let tc = format!("0:{}", (index + 1).to_string().repeat(64));
                let mut backend = PoolTestBackend::new(
                    Arc::new(Mutex::new(Vec::new())),
                    tc.clone(),
                    offered[index],
                    matched,
                    matched != 0,
                    (index + 1) as i64,
                );
                backend.price_per_tick = dexdo_core::PRICE_STEP as u64;
                let chain = Arc::new(backend);
                let market = dexdo_core::MarketManifest {
                    network: "test-chain".into(),
                    frame_model: "model-x".into(),
                    model_hash: dexdo_core::model_hash_for("model-x"),
                    inference_order_book: format!("0:{}", "b".repeat(64)),
                    root_model: format!("0:{}", "c".repeat(64)),
                    token_contract: tc.clone(),
                    seller_note: fixture.note.clone(),
                    nonce: (index + 1) as u64,
                    price_per_tick: u128::from(chain.price_per_tick),
                    max_ticks: u128::from(offered[index]),
                    all_or_none: false,
                };
                let deal = SellerPoolDeal {
                    chain: chain.clone(),
                    cfg: SellerConfig {
                        token_contract: tc.clone(),
                        price_per_tick: chain.price_per_tick,
                        max_ticks: offered[index],
                        subscription: false,
                        all_or_none: false,
                        gateway_advertise: "127.0.0.1:9000".into(),
                        mock_token_count: 2,
                    },
                    watch: dexdo::seller::SellerMatchWatchConfig {
                        cursor_path: seller_watch_cursor_path(Some(fixture.root.path()), &tc)
                            .unwrap(),
                        poll_interval: DEFAULT_MATCH_POLL_INTERVAL,
                    },
                    upstream: dexdo::seller::UpstreamConfig::Mock,
                    nonce: market.nonce,
                    market: Some(market),
                };
                save_pool_deal_handle(&fixture.context(), &deal).unwrap();
                fixture.deals.push(deal);
                fixture.chains.push(chain);
            }
            for index in 0..2 {
                fixture.write_fill(
                    index,
                    dexdo::seller::SellerFillLineage {
                        order_id: u128::from(offered[index]),
                        offered_ticks: offered[index],
                        matched_ticks: [first_fill, second_fill][index],
                        residual_ticks: offered[index + 1],
                        price_per_tick: fixture.chains[index].price_per_tick,
                        replacement_nonce: Some(fixture.deals[index + 1].nonce),
                        replacement_token_contract: Some(
                            fixture.deals[index + 1].cfg.token_contract.clone(),
                        ),
                    },
                    false,
                );
            }
            fixture.terminal(1);
            fixture
        }

        fn context(&self) -> SellerPoolContext<'_> {
            SellerPoolContext {
                deals_dir: Some(self.root.path()),
                contracts: std::path::Path::new("manifest/deployed.manifest.json"),
                note_addr: &self.note,
                frame_model: "model-x",
                gateway_advertise: "127.0.0.1:9000",
                advertise_probe: Default::default(),
            }
        }

        fn write_fill(&self, index: usize, fill: dexdo::seller::SellerFillLineage, retired: bool) {
            let deal = &self.deals[index];
            std::fs::create_dir_all(deal.watch.cursor_path.parent().unwrap()).unwrap();
            std::fs::write(
                &deal.watch.cursor_path,
                serde_json::to_vec(&serde_json::json!({
                    "version": 1, "token_contract": deal.cfg.token_contract,
                    "source": MatchWatchCursor::new(0), "last_polled_unix": null,
                    "opened_at_unix": null, "fill": fill, "unsold_retired": retired,
                    "subscription": false,
                }))
                .unwrap(),
            )
            .unwrap();
        }

        fn terminal(&self, index: usize) {
            self.chains[index].settle_and_lose_getdeal();
            *self.chains[index].terminal_settlement.lock().unwrap() =
                Some(dexdo_core::DealTerminalSettlement::StreamStopped {
                    to_seller: 0,
                    refund_to_buyer: 0,
                });
        }

        fn remove_record(&self, index: usize) {
            let (path, _) = deals::list_deal_handles(self.root.path())
                .unwrap()
                .into_iter()
                .find(|(_, handle)| {
                    deals::normalize_addr(&handle.token_contract)
                        == deals::normalize_addr(&self.deals[index].cfg.token_contract)
                })
                .unwrap();
            std::fs::remove_file(path).unwrap();
        }

        async fn load(&self) -> Result<Vec<SellerPoolDeal>> {
            load_seller_pool_deals(&self.context(), self.deals[0].clone(), 2, |market| {
                let chain = self
                    .chains
                    .iter()
                    .find(|chain| {
                        deals::normalize_addr(&chain.token_contract)
                            == deals::normalize_addr(&market.token_contract)
                    })
                    .unwrap()
                    .clone();
                Ok((
                    chain as Arc<dyn ChainBackend>,
                    dexdo::seller::UpstreamConfig::Mock,
                ))
            })
            .await
        }

        async fn restart(&self) -> Result<()> {
            let mut pool = self.load().await?;
            let seller = dexdo::seller::start_gateway_with_note(
                "127.0.0.1:0".parse().unwrap(),
                dexdo::seller::UpstreamConfig::Mock,
                Arc::new(LocalNote::generate()),
            )
            .await
            .unwrap();
            let gateway = seller.listen_addr.to_string();
            for deal in &mut pool {
                deal.cfg.gateway_advertise = gateway.clone();
            }
            let mut context = self.context();
            context.gateway_advertise = &gateway;
            let provisions = Arc::new(AtomicU64::new(0));
            let mut provision = |_: String, _: String, _: u64, _: u64, _: u64| {
                provisions.fetch_add(1, Ordering::Relaxed);
                futures::future::ready(Err(anyhow::anyhow!(
                    "historical successor must not be provisioned again"
                )))
            };
            let shutdown = async {
                if self.chains[0].exists.load(Ordering::Relaxed) {
                    while self.chains[0].open_calls.load(Ordering::Relaxed) == 0 {
                        tokio::task::yield_now().await;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            .fuse();
            tokio::pin!(shutdown);
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                run_seller_pool(
                    &seller,
                    pool,
                    context,
                    &pool_test_policy(3),
                    &mut provision,
                    shutdown.as_mut(),
                    &mut false,
                ),
            )
            .await
            .expect("restart must finish");
            seller.server_task.abort();
            let _ = seller.server_task.await;
            assert_eq!(
                provisions.load(Ordering::Relaxed),
                0,
                "no repeated provision of B or parent residual"
            );
            if !self.chains[1].exists.load(Ordering::Relaxed) {
                assert_eq!(
                    self.chains[1].open_calls.load(Ordering::Relaxed),
                    0,
                    "terminal B needs no serving task"
                );
            }
            assert!(
                self.chains
                    .iter()
                    .all(|chain| chain.post_calls.load(Ordering::Relaxed) == 0),
                "existing capacity must not be reposted"
            );
            result
        }
    }

    #[tokio::test]
    async fn linked_terminal_successor_survives_production_loader_and_restarts() {
        let fixture = Fixture::new(2, 2, 96);
        let known = fixture
            .load()
            .await
            .unwrap()
            .into_iter()
            .map(|deal| (deals::normalize_addr(&deal.cfg.token_contract), deal))
            .collect();
        assert_eq!(
            seller_pool_occupied_capacity(
                Some(fixture.root.path()),
                &fixture.note,
                &fixture.note,
                &known
            )
            .await
            .unwrap(),
            2,
            "historical B occupies no live capacity slot"
        );
        for _ in 0..3 {
            fixture.restart().await.unwrap();
            assert_eq!(
                fixture.chains[0].open_calls.load(Ordering::Relaxed),
                1,
                "paid parent is restored without duplicate open"
            );
            assert_eq!(
                deals::list_deal_handles(fixture.root.path()).unwrap().len(),
                3
            );
        }
    }

    #[tokio::test]
    async fn terminal_ancestors_preserve_the_existing_tail() {
        let fixture = Fixture::new(2, 30, 68);
        fixture.terminal(0);
        fixture.restart().await.unwrap();
        fixture.restart().await.unwrap();
        assert_eq!(fixture.chains[0].open_calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn active_successor_keeps_its_paid_serving_obligation() {
        let fixture = Fixture::new(2, 2, 96);
        fixture.chains[1].exists.store(true, Ordering::Relaxed);
        fixture.chains[1]
            .getdeal_gone
            .store(false, Ordering::Relaxed);
        *fixture.chains[1].terminal_settlement.lock().unwrap() = None;
        fixture.restart().await.unwrap();
        assert_eq!(fixture.chains[1].open_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn unmatched_or_retired_successor_is_never_redeployed() {
        for retired in [false, true] {
            let fixture = Fixture::new(2, 2, 96);
            fixture.remove_record(2);
            let child = &fixture.chains[1];
            child.exists.store(true, Ordering::Relaxed);
            child.getdeal_gone.store(false, Ordering::Relaxed);
            child.matched.store(false, Ordering::Relaxed);
            child.owner_fills.lock().unwrap().clear();
            *child.terminal_settlement.lock().unwrap() = None;
            child.rests.store(!retired, Ordering::Relaxed);
            child.never_expires.store(true, Ordering::Relaxed);
            child.cancel_confirms.store(true, Ordering::Relaxed);
            std::fs::write(
                &fixture.deals[1].watch.cursor_path,
                serde_json::to_vec(&serde_json::json!({
                    "version": 1, "token_contract": child.token_contract,
                    "source": MatchWatchCursor::new(0), "last_polled_unix": null,
                    "opened_at_unix": null, "fill": null, "unsold_retired": retired,
                    "subscription": false,
                }))
                .unwrap(),
            )
            .unwrap();
            fixture.restart().await.unwrap();
            assert_eq!(child.open_calls.load(Ordering::Relaxed), 0);
            assert_eq!(
                fixture.chains[0].seller_stop_calls.load(Ordering::Relaxed),
                0,
                "retiring a child must preserve its paid parent"
            );
        }
    }

    #[tokio::test]
    async fn fully_matched_terminal_successor_is_already_accounted_for() {
        let fixture = Fixture::new(2, 2, 96);
        fixture.remove_record(2);
        let deal = &fixture.deals[1];
        fixture.write_fill(
            1,
            dexdo::seller::SellerFillLineage {
                order_id: u128::from(deal.cfg.max_ticks),
                offered_ticks: deal.cfg.max_ticks,
                matched_ticks: deal.cfg.max_ticks,
                residual_ticks: 0,
                price_per_tick: deal.cfg.price_per_tick,
                replacement_nonce: None,
                replacement_token_contract: None,
            },
            false,
        );
        fixture.restart().await.unwrap();
        fixture.restart().await.unwrap();
    }

    #[tokio::test]
    async fn issue_2307_unconfirmed_successor_does_not_stop_paid_deals() {
        for failure in [
            "receipt_missing",
            "history_unavailable",
            "terms_unavailable",
        ] {
            let fixture = Fixture::new(2, 2, 96);
            if failure == "terms_unavailable" {
                fixture.chains[1]
                    .terms_fail_once
                    .store(true, Ordering::Relaxed);
            } else if failure == "history_unavailable" {
                fixture.chains[1]
                    .terminal_read_failure
                    .store(true, Ordering::Relaxed);
            } else {
                *fixture.chains[1].terminal_settlement.lock().unwrap() = None;
            }
            if failure == "terms_unavailable" {
                fixture.restart().await.expect(
                    "a transient terms read recovers before terminal receipt reconciliation",
                );
                assert_eq!(fixture.chains[1].open_calls.load(Ordering::Relaxed), 0);
                assert_eq!(fixture.chains[1].post_calls.load(Ordering::Relaxed), 0);
            } else {
                let fill = dexdo::seller::read_seller_fill_lineage(
                    &fixture.deals[0].watch.cursor_path,
                    &fixture.deals[0].cfg.token_contract,
                )
                .unwrap();
                let loaded = fixture.load().await.unwrap();
                assert!(
                    loaded
                        .iter()
                        .all(|deal| deal.nonce != fixture.deals[1].nonce),
                    "an unconfirmed successor must not be adopted as terminal"
                );
                for _ in 0..3 {
                    fixture
                        .restart()
                        .await
                        .expect("unavailable successor history must not stop paid parent or tail");
                    assert_eq!(
                        dexdo::seller::read_seller_fill_lineage(
                            &fixture.deals[0].watch.cursor_path,
                            &fixture.deals[0].cfg.token_contract,
                        )
                        .unwrap(),
                        fill,
                        "the durable successor link must still prevent repeated provision"
                    );
                }
            }
            assert_eq!(fixture.chains[0].open_calls.load(Ordering::Relaxed), 1);
            assert_eq!(fixture.chains[2].open_calls.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn ambiguous_pending_successor_keeps_its_identity_without_resubmit() {
        let fixture = Fixture::new(2, 2, 96);
        *fixture.chains[1].terminal_settlement.lock().unwrap() = None;
        let (path, _) = deals::list_deal_handles(fixture.root.path())
            .unwrap()
            .into_iter()
            .find(|(_, handle)| {
                deals::normalize_addr(&handle.token_contract)
                    == deals::normalize_addr(&fixture.deals[1].cfg.token_contract)
            })
            .unwrap();
        deals::persist_provision_pending(&path, true).unwrap();
        fixture.restart().await.unwrap();
        assert!(deals::load_deal_record(&path).unwrap().provision_pending);
        let fill = dexdo::seller::read_seller_fill_lineage(
            &fixture.deals[0].watch.cursor_path,
            &fixture.deals[0].cfg.token_contract,
        )
        .unwrap()
        .unwrap();
        assert_eq!(fill.replacement_nonce, Some(fixture.deals[1].nonce));
        assert_eq!(
            deals::normalize_addr(fill.replacement_token_contract.as_deref().unwrap()),
            deals::normalize_addr(&fixture.deals[1].cfg.token_contract)
        );
    }

    #[tokio::test]
    async fn missing_or_inconsistent_successor_records_refuse_recovery() {
        for field in [
            "missing",
            "missing_tail",
            "note",
            "model",
            "nonce",
            "price",
            "ticks",
            "tc",
            "cycle",
        ] {
            let fixture = Fixture::new(2, 2, 96);
            let (path, _) = deals::list_deal_handles(fixture.root.path())
                .unwrap()
                .into_iter()
                .find(|(_, handle)| {
                    deals::normalize_addr(&handle.token_contract)
                        == deals::normalize_addr(&fixture.deals[1].cfg.token_contract)
                })
                .unwrap();
            if field == "missing_tail" {
                fixture.remove_record(2);
            } else if field == "missing" {
                std::fs::remove_file(path).unwrap();
            } else if matches!(field, "tc" | "cycle") {
                let deal = &fixture.deals[0];
                let mut fill = dexdo::seller::read_seller_fill_lineage(
                    &deal.watch.cursor_path,
                    &deal.cfg.token_contract,
                )
                .unwrap()
                .unwrap();
                fill.replacement_token_contract = Some(if field == "cycle" {
                    deal.cfg.token_contract.clone()
                } else {
                    format!("0:{}", "d".repeat(64))
                });
                fixture.write_fill(0, fill, false);
            } else {
                let mut deal = fixture.deals[1].clone();
                let market = deal.market.as_mut().unwrap();
                match field {
                    "note" => market.seller_note = format!("0:{}", "d".repeat(64)),
                    "model" => {
                        market.frame_model = "other-model".into();
                        market.model_hash = dexdo_core::model_hash_for("other-model");
                    }
                    "nonce" => market.nonce += 10,
                    "price" => market.price_per_tick += dexdo_core::PRICE_STEP,
                    "ticks" => market.max_ticks -= 1,
                    _ => unreachable!(),
                }
                save_pool_deal_handle(&fixture.context(), &deal).unwrap();
            }
            assert!(
                fixture.restart().await.is_err(),
                "{field}: a bad link must fail before pool writes"
            );
            assert!(fixture
                .chains
                .iter()
                .all(|chain| chain.post_calls.load(Ordering::Relaxed) == 0));
        }
    }

    proptest::proptest! {
        #[test]
        fn partial_fills_conserve_capacity_across_terminal_generations(
            first in 2u64..128, second in 2u64..128, remaining in 2u64..512,
            parent_terminal in proptest::bool::ANY,
            successor_history in 0u8..3,
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let fixture = Fixture::new(first, second, remaining);
                if parent_terminal { fixture.terminal(0); }
                if successor_history == 1 {
                    *fixture.chains[1].terminal_settlement.lock().unwrap() = None;
                } else if successor_history == 2 {
                    fixture.chains[1].terminal_read_failure.store(true, Ordering::Relaxed);
                }
                for _ in 0..2 {
                    fixture.restart().await.unwrap();
                    let loaded = fixture.load().await.unwrap();
                    assert_eq!(loaded.len(), if successor_history == 0 { 3 } else { 2 },
                        "only confirmed terminal B may be adopted");
                    assert_eq!(loaded.iter().filter(|deal| deal.nonce == 3).count(), 1);
                    let fills = fixture.deals[..2].iter().map(|deal| {
                        dexdo::seller::read_seller_fill_lineage(&deal.watch.cursor_path,
                            &deal.cfg.token_contract).unwrap().unwrap().matched_ticks
                    }).sum::<u64>();
                    assert_eq!(fills + remaining, fixture.deals[0].cfg.max_ticks);
                }
            });
        }
    }
}
