type RecoveryCursorReadHook = (PathBuf, Box<dyn Fn() -> Result<()>>);
thread_local! {
    static RECOVERY_CURSOR_READ_HOOK: std::cell::RefCell<Option<RecoveryCursorReadHook>> = const { std::cell::RefCell::new(None) };
}

struct RecoveryCursorHookGuard(PathBuf);
impl Drop for RecoveryCursorHookGuard {
    fn drop(&mut self) {
        RECOVERY_CURSOR_READ_HOOK.with(|slot| {
            if slot
                .borrow()
                .as_ref()
                .is_some_and(|(path, _)| path == &self.0)
            {
                slot.borrow_mut().take();
            }
        });
    }
}

fn recovery_cursor_hook(
    path: &Path,
    hook: impl Fn() -> Result<()> + 'static,
) -> RecoveryCursorHookGuard {
    RECOVERY_CURSOR_READ_HOOK
        .with(|slot| *slot.borrow_mut() = Some((path.to_owned(), Box::new(hook))));
    RecoveryCursorHookGuard(path.to_owned())
}

pub(super) fn before_recovery_cursor_read(path: &Path) -> Result<()> {
    RECOVERY_CURSOR_READ_HOOK.with(|slot| {
        if let Some((target, hook)) = slot.borrow().as_ref() {
            if target == path {
                return hook();
            }
        }
        Ok(())
    })
}

#[tokio::test]
async fn issue_2294_review_watch_keeps_cursor_read_recovery_and_authenticated_routes() {
    for kind in [
        std::io::ErrorKind::PermissionDenied,
        std::io::ErrorKind::WouldBlock,
    ] {
        let (_dir, path) = temp_cursor_path("2294-recover-known-match");
        let seller = start_gateway_with_note(
            "127.0.0.1:0".parse().unwrap(),
            UpstreamConfig::Mock,
            Arc::new(LocalNote::generate()),
        )
        .await
        .unwrap();
        let buyer = crate::buyer::Buyer::generate();
        let healthy_buyer = crate::buyer::Buyer::generate();
        let mut cfg = test_cfg(&chain_address('7'));
        cfg.gateway_advertise = seller.listen_addr.to_string();
        cfg.mock_token_count = 1;
        let mut healthy_cfg = cfg.clone();
        healthy_cfg.token_contract = chain_address('8');
        let mut backend = PollBackend::with_state(
            sample_match(&cfg.token_contract, buyer.note.pubkey()),
            true,
            true,
        );
        backend.record_created_at = now_unix().unwrap() as i64 + 1;
        let healthy_backend = PollBackend::with_state(
            sample_match(&healthy_cfg.token_contract, healthy_buyer.note.pubkey()),
            true,
            true,
        );
        provision_match(&seller, &backend, &cfg, backend.matched.clone().unwrap())
            .await
            .unwrap();
        provision_match(
            &seller,
            &healthy_backend,
            &healthy_cfg,
            healthy_backend.matched.clone().unwrap(),
        )
        .await
        .unwrap();
        let retained = seller.state.delivery(&cfg.token_contract);
        let handover = Handover {
            endpoint: format!("https://{}", seller.listen_addr),
            tls_fingerprint: seller.tls_fingerprint.clone(),
        };
        buyer
            .connect_and_stream(&handover, &cfg.token_contract, "mock", 1)
            .await
            .unwrap();
        let unavailable = Arc::new(AtomicBool::new(true));
        let attempts = Arc::new(AtomicU64::new(0));
        let fault_unavailable = unavailable.clone();
        let fault_attempts = attempts.clone();
        let _guard = recovery_cursor_hook(&path, move || {
            fault_attempts.fetch_add(1, Ordering::Relaxed);
            if fault_unavailable.load(Ordering::Acquire) {
                Err(std::io::Error::new(kind, "temporary known-match cursor read outage").into())
            } else {
                Ok(())
            }
        });
        let watch = SellerMatchWatchConfig {
            cursor_path: path.clone(),
            poll_interval: dexdo_core::params::DEFAULT_MATCH_POLL_INTERVAL,
        };
        let recovery = watch_and_serve_match(&seller, &backend, &cfg, &watch);
        tokio::pin!(recovery);
        assert!(
            futures::poll!(recovery.as_mut()).is_pending(),
            "a storage read after successful polling must stay owned by this watcher"
        );
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert!(backend.polls.load(Ordering::Relaxed) > 0);
        assert!(read_seller_fill_lineage(&path, &cfg.token_contract)
            .unwrap()
            .is_some());
        let refusal = buyer
            .connect_and_stream(&handover, &cfg.token_contract, "mock", 1)
            .await
            .expect_err("accounting recovery pauses delivery without removing authorization");
        assert!(
            format!("{refusal:#}").contains("SELLER_CHAIN_UNAVAILABLE"),
            "{refusal:#}"
        );
        let healthy = healthy_buyer
            .connect_and_stream(&handover, &healthy_cfg.token_contract, "mock", 1)
            .await
            .unwrap();
        assert_eq!(healthy.received, 1);
        unavailable.store(false, Ordering::Release);
        tokio::time::pause();
        let recovered = tokio::time::timeout(2 * watch.poll_interval, recovery.as_mut())
            .await
            .unwrap()
            .unwrap();
        tokio::time::resume();
        let original = backend.matched.as_ref().unwrap();
        assert_eq!(recovered.token_contract, original.token_contract);
        assert_eq!(recovered.buyer_pubkey, original.buyer_pubkey);
        assert_eq!(recovered.price_per_tick, original.price_per_tick);
        assert!(attempts.load(Ordering::Relaxed) >= 2);
        let response = buyer
            .connect_and_stream(&handover, &cfg.token_contract, "mock", 1)
            .await
            .unwrap();
        assert_eq!(response.received, 1);
        assert!(Arc::ptr_eq(
            &retained.count,
            &seller.state.delivery(&cfg.token_contract).count
        ));
        assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
        assert_eq!(healthy_backend.opens.load(Ordering::Relaxed), 0);
        assert!(!seller.server_task.is_finished());
        seller.server_task.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn issue_2294_review_watch_rejects_corrupt_and_foreign_recovery_cursors() {
    for foreign in [false, true] {
        let (_dir, path) = temp_cursor_path("2294-invalid-known-cursor");
        let seller = test_seller();
        let cfg = test_cfg("tc-review-cursor");
        let mut backend = PollBackend::with_state(
            sample_match(&cfg.token_contract, LocalNote::generate().pubkey()),
            true,
            true,
        );
        backend.record_created_at = now_unix().unwrap() as i64 + 1;
        let target = path.clone();
        let _guard = recovery_cursor_hook(&path, move || {
            if foreign {
                let mut value: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&target)?)?;
                value["token_contract"] = serde_json::json!("tc-foreign-cursor");
                std::fs::write(&target, serde_json::to_vec(&value)?)?;
            } else {
                std::fs::write(&target, b"{broken cursor")?;
            }
            Ok(())
        });
        let watch = SellerMatchWatchConfig {
            cursor_path: path,
            poll_interval: dexdo_core::params::DEFAULT_MATCH_POLL_INTERVAL,
        };
        let error = tokio::time::timeout(
            watch.poll_interval,
            watch_and_serve_match(&seller, &backend, &cfg, &watch),
        )
        .await
        .expect("invalid cursors must fail without entering retry")
        .unwrap_err();
        assert!(!recoverable_seller_read(&error));
        let message = format!("{error:#}");
        assert!(
            if foreign {
                message.contains("is for token_contract")
            } else {
                message.contains("parse seller watch cursor")
            },
            "{message}"
        );
        assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
        seller.server_task.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn issue_2294_review_recovered_match_cannot_change_tc_buyer_or_price() {
    for field in ["tc", "buyer", "price"] {
        let (_dir, path) = temp_cursor_path("2294-recovered-match-identity");
        let seller = test_seller();
        let cfg = test_cfg("tc-review-identity");
        let mut backend = PollBackend::with_state(
            sample_match(&cfg.token_contract, LocalNote::generate().pubkey()),
            true,
            true,
        );
        backend.record_created_at = now_unix().unwrap() as i64 + 1;
        let mut observed = backend.matched.clone().unwrap();
        match field {
            "tc" => observed.token_contract = "tc-foreign".into(),
            "buyer" => observed.buyer_pubkey = LocalNote::generate().pubkey(),
            "price" => observed.price_per_tick += 1,
            _ => unreachable!(),
        }
        let watch = SellerMatchWatchConfig {
            cursor_path: path,
            poll_interval: dexdo_core::params::DEFAULT_MATCH_POLL_INTERVAL,
        };
        let error = tokio::time::timeout(
            watch.poll_interval,
            recover_known_match_fill(&seller, &backend, &cfg, &watch, &observed),
        )
        .await
        .expect("foreign match identity must fail without retry")
        .unwrap_err();
        assert!(!recoverable_seller_read(&error));
        assert!(error
            .to_string()
            .contains("does not match the observed deal"));
        assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
        seller.server_task.abort();
    }
}
