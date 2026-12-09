fn issue_2211_cursor(cfg: &SellerConfig, matched_ticks: Option<u64>) -> SellerMatchWatchCursor {
    let mut cursor = SellerMatchWatchCursor::new(&cfg.token_contract).unwrap();
    cursor.source = MatchWatchCursor::new(0);
    cursor
        .source
        .record_seen_batch([(1, cfg.token_contract.clone())]);
    if let Some(ticks) = matched_ticks {
        cursor
            .record_fill(
                cfg,
                cfg.price_per_tick,
                cfg.max_ticks,
                &MatchedFill {
                    order_id: 1,
                    token_contract: cfg.token_contract.clone(),
                    ticks: u128::from(ticks),
                    price_per_tick: u128::from(cfg.price_per_tick),
                },
            )
            .unwrap();
    }
    cursor
}

#[tokio::test]
async fn issue_2211_saved_fills_resume_without_history_reads() {
    let (dir, _) = temp_cursor_path("2211-saved");
    let seller = test_seller();
    let buyer = LocalNote::generate();
    let mut history_reads = 0;
    let mut state_reads = 0;
    let started = std::time::Instant::now();
    for index in 0..24 {
        let tc = format!("tc-2211-{index}");
        let cfg = test_cfg(&tc);
        let backend = PollBackend::with_state(sample_match(&tc, buyer.pubkey()), true, true);
        let mut saved = issue_2211_cursor(&cfg, Some(3));
        saved.opened_at_unix = Some(1);
        let path = dir.path().join(format!("{index}.json"));
        saved.save(&path).unwrap();
        let (cursor, found) = poll_match(&seller, &backend, &cfg, &path, true)
            .await
            .unwrap();
        assert_eq!(found.unwrap().buyer_pubkey, buyer.pubkey());
        assert_eq!(cursor.fill, saved.fill);
        assert_eq!(cursor.source, saved.source);
        assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
        history_reads += backend.polls.load(Ordering::Relaxed);
        state_reads += backend.state_reads.load(Ordering::Relaxed);
    }
    seller.server_task.abort();
    eprintln!("issue_2211 saved_handles=24 history_reads={history_reads} state_reads={state_reads} elapsed={:?}", started.elapsed());
    assert!(
        state_reads >= 24,
        "resume still checks the current deal state"
    );
    assert_eq!(
        history_reads, 0,
        "saved fills do not need owner history again"
    );
}

#[tokio::test]
async fn issue_2211_known_or_opened_legacy_match_reads_full_history_once() {
    for known_matched in [true, false] {
        let (_dir, path) = temp_cursor_path("2211-legacy");
        let seller = test_seller();
        let cfg = test_cfg("tc-2211-legacy");
        let buyer = LocalNote::generate();
        let backend = PollBackend::with_state(
            sample_match(&cfg.token_contract, buyer.pubkey()),
            true,
            true,
        )
        .with_matched_ticks(3);
        let mut saved = issue_2211_cursor(&cfg, None);
        saved.source.since_unix = 100;
        saved.opened_at_unix = (!known_matched).then_some(1);
        saved.save(&path).unwrap();
        let (cursor, found) = poll_match(&seller, &backend, &cfg, &path, known_matched)
            .await
            .unwrap();
        assert!(found.is_some());
        let fill = cursor.fill.unwrap();
        assert_eq!(
            (fill.offered_ticks, fill.matched_ticks, fill.residual_ticks),
            (8, 3, 5)
        );
        assert!(fill.replacement_nonce.is_none());
        assert!(fill.replacement_token_contract.is_none());
        assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
        seller.server_task.abort();
        let reads = backend.polls.load(Ordering::Relaxed);
        eprintln!("issue_2211 legacy known_matched={known_matched} history_reads={reads}");
        assert_eq!(
            reads, 1,
            "recover old fills directly instead of reading history twice"
        );
    }
}

#[tokio::test]
async fn issue_2211_missing_legacy_history_never_fabricates_a_fill() {
    let (_dir, path) = temp_cursor_path("2211-missing");
    let seller = test_seller();
    let cfg = test_cfg("tc-2211-missing");
    let buyer = LocalNote::generate();
    let mut backend = PollBackend::with_state(
        sample_match(&cfg.token_contract, buyer.pubkey()),
        true,
        true,
    );
    backend.omit_fill_history = true;
    let saved = issue_2211_cursor(&cfg, None);
    saved.save(&path).unwrap();
    let original = std::fs::read(&path).unwrap();
    let (cursor, found) = poll_match(&seller, &backend, &cfg, &path, true)
        .await
        .unwrap();
    assert!(found.is_none());
    assert!(cursor.fill.is_none());
    assert_eq!(cursor.source, saved.source);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
    assert_eq!(backend.polls.load(Ordering::Relaxed), 1);
    backend.omit_fill_history = false;
    let (cursor, found) = poll_match(&seller, &backend, &cfg, &path, true)
        .await
        .unwrap();
    assert!(found.is_some());
    assert!(
        cursor.fill.is_some(),
        "late owner history must still be recovered"
    );
    assert_eq!(backend.polls.load(Ordering::Relaxed), 2);
    assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
    seller.server_task.abort();
}

#[tokio::test]
async fn issue_2211_failed_legacy_history_preserves_the_saved_cursor() {
    let (_dir, path) = temp_cursor_path("2211-history-failure");
    let seller = test_seller();
    let cfg = test_cfg("tc-2211-history-failure");
    let buyer = LocalNote::generate();
    let backend = PollBackend::with_state(
        sample_match(&cfg.token_contract, buyer.pubkey()),
        true,
        true,
    )
    .with_poll_failures(1);
    issue_2211_cursor(&cfg, None).save(&path).unwrap();
    let original = std::fs::read(&path).unwrap();
    assert!(poll_match(&seller, &backend, &cfg, &path, true)
        .await
        .is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(backend.polls.load(Ordering::Relaxed), 1);
    assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
    seller.server_task.abort();
}

#[tokio::test]
async fn issue_2211_saved_fill_does_not_bypass_a_failed_current_state_read() {
    let (_dir, path) = temp_cursor_path("2211-state-failure");
    let seller = test_seller();
    let cfg = test_cfg("tc-2211-state-failure");
    let buyer = LocalNote::generate();
    let backend = PollBackend::with_state(
        sample_match(&cfg.token_contract, buyer.pubkey()),
        true,
        true,
    )
    .with_state_failures(1);
    issue_2211_cursor(&cfg, Some(3)).save(&path).unwrap();
    let original = std::fs::read(&path).unwrap();
    assert!(poll_match(&seller, &backend, &cfg, &path, true)
        .await
        .is_err());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(backend.state_reads.load(Ordering::Relaxed), 1);
    assert_eq!(backend.polls.load(Ordering::Relaxed), 0);
    assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
    seller.server_task.abort();
}

proptest::proptest! {
    #[test]
    fn issue_2211_saved_partial_fill_accounting_is_unchanged(
        offered in u64::try_from(MIN_STREAM_BUY_TICKS).expect("minimum tick count fits u64")..=64,
        fraction in 1u64..=64,
        known_matched in proptest::bool::ANY,
    ) {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let (_dir, path) = temp_cursor_path("2211-partial");
            let seller = test_seller();
            let mut cfg = test_cfg("tc-2211-partial");
            cfg.max_ticks = offered;
            let matched = 1 + (fraction - 1) % offered;
            let buyer = LocalNote::generate();
            let backend = PollBackend::with_state(sample_match(&cfg.token_contract, buyer.pubkey()), true, true)
                .with_offer_ticks(offered).with_matched_ticks(u128::from(matched)).with_poll_failures(1);
            let saved = issue_2211_cursor(&cfg, Some(matched));
            saved.save(&path).unwrap();
            let (cursor, found) = poll_match(&seller, &backend, &cfg, &path, known_matched).await.unwrap();
            assert_eq!(found.unwrap().token_contract, cfg.token_contract);
            assert_eq!(cursor.fill, saved.fill);
            assert_eq!(cursor.source, saved.source);
            assert_eq!(backend.polls.load(Ordering::Relaxed), 0);
            assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
            seller.server_task.abort();
        });
    }
}
