use super::*;
use proptest::prelude::*;

// Only typed failures: serving must not depend on an error's wording or classification.
fn read_errors() -> Vec<dexdo_core::ChainError> {
    use dexdo_core::ChainError;
    vec![
        ChainError::OrderUnavailable(String::new()),
        ChainError::NoMatch(String::new()),
        ChainError::NoStream(String::new()),
        ChainError::EndpointsFile(String::new()),
        ChainError::Chain(String::new()),
        ChainError::Transport(String::new()),
        ChainError::OpenUnconfirmed(String::new()),
        ChainError::Contract(String::new()),
        ChainError::DuplicateSell(String::new()),
        ChainError::AmbiguousSubmit(String::new()),
        ChainError::MoneySubmitPreparation(String::new()),
        ChainError::MoneySubmitRejected(String::new()),
        ChainError::Limit(String::new()),
        ChainError::ClaimHighWaterResync {
            attempted: 0,
            on_chain: 1,
        },
        ChainError::ClaimWindowRefused(String::new()),
        ChainError::ClaimReplayRecovery {
            message: String::new(),
            observed: None,
            read_failure: None,
        },
        ChainError::UnsafeClaimState(String::new()),
    ]
}

#[tokio::test]
async fn issue_2288_failed_background_reads_keep_serving_and_recover() {
    for subscription in [false, true] {
        let harness = weekly_route_harness(PROBE_CLAIM, subscription).await;
        let deal = harness.deals.current().await.unwrap();
        observe_deal(&harness.deals).await;
        assert_eq!(harness.ask(1).await.0, reqwest::StatusCode::OK);

        let failures = read_errors();
        let failed_reads = failures.len();
        harness
            .chain
            .deal_state_errors
            .lock()
            .unwrap()
            .extend(failures);
        for attempted in 1..=failed_reads {
            observe_deal(&harness.deals).await;
            assert_eq!(harness.chain.deal_state_reads(), 1 + attempted);
            assert!(!deal.session.is_closed());
            assert!(!deal.session.is_settled());
            assert_eq!(harness.ask(1).await.0, reqwest::StatusCode::OK);
        }

        observe_deal(&harness.deals).await;
        assert_eq!(harness.chain.deal_state_reads(), failed_reads + 2);
        for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
            for stream in [false, true] {
                assert_eq!(
                    harness.ask_full(path, 1, "", stream).await.0,
                    reqwest::StatusCode::OK
                );
            }
        }
        assert!(!deal.session.is_closed());
        assert_eq!(harness.chain.foreign_money_calls(), 0);
        assert_eq!(harness.chain.settle_calls(), 0);
        assert_eq!(harness.chain.dispute_calls(), 0);

        // Explicit absence is a successful answer, not a read failure.
        deal.observe_deal_state(&Ok(None)).await;
        assert!(deal.session.is_closed());
        assert_eq!(harness.ask(1).await.0, reqwest::StatusCode::GONE);
        assert_eq!(harness.chain.foreign_money_calls(), 0);
        harness.shutdown().await;
    }
}

proptest! {
    #[test]
    fn issue_2288_read_failures_never_change_serving_or_submit_money(
        reads in prop::collection::vec(0..=read_errors().len(), 1..24),
        independently_closed in any::<bool>(),
    ) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let chain = Arc::new(RecordingSettleChain::default());
            let session = SessionSettle::new(
                chain.clone(),
                "tc-2288".into(),
                Arc::new(dexdo_core::LocalNote::generate()),
            );
            let state = opened_deal_state(TEST_DEPOSIT, unix_now_secs());
            session.check_open_for_serving(&Ok(Some(state))).await.unwrap();
            if independently_closed {
                session.close_local_api(ClosureCategory::DeadGateway, Some("fail_closed"));
            }
            for index in reads {
                let mut failures = read_errors();
                let read = if index == failures.len() {
                    Ok(Some(state))
                } else {
                    Err(failures.remove(index))
                };
                let result = session.check_open_for_serving(&read).await;
                match read {
                    Ok(_) => assert!(result.is_ok()),
                    Err(_) => assert_eq!(
                        result.unwrap_err().code,
                        ConsumerErrorCode::DealStateUnavailable
                    ),
                }
                assert_eq!(session.is_closed(), independently_closed);
                assert!(!session.is_settled());
                assert_eq!(chain.stop_calls.load(Ordering::SeqCst), 0);
                assert_eq!(chain.recovery_stop_calls.load(Ordering::SeqCst), 0);
                assert_eq!(chain.cleanup_unopened_calls.load(Ordering::SeqCst), 0);
                assert_eq!(chain.dispute_calls.load(Ordering::SeqCst), 0);
            }
            session.disable_drop_backup();
        });
    }
}
