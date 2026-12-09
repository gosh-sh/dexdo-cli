use super::super::error::capacity_rejection;
use super::*;

fn assert_refusal(body: &str, code: &str, action: &str, path: &str) {
    let body: serde_json::Value = serde_json::from_str(body).expect("JSON refusal");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], code, "{body}");
    assert_eq!(body["error"]["recovery_action"], action, "{body}");
    assert!(body["error"]["message"]
        .as_str()
        .is_some_and(|m| !m.is_empty()));
    if path == "/v1/messages" {
        assert_eq!(body["type"], "error");
    }
}

#[tokio::test]
async fn budget_causes_reach_each_http_surface() {
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        for stream in [false, true] {
            for (subscription, code, action) in [
                (false, "deal_budget_exhausted", "new_purchase"),
                (true, "subscription_budget_exhausted", "wait_for_next_cycle"),
            ] {
                let harness = weekly_route_harness(WEEK_QUOTA - 2, subscription).await;
                let (status, body) = harness.ask_full(path, 2, "", false).await;
                assert_eq!(status, reqwest::StatusCode::OK, "{body}");
                let (status, body) = harness.ask_full(path, 1, "", stream).await;
                assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE, "{body}");
                assert_refusal(&body, code, action, path);
                if !subscription {
                    assert!(
                        !body.contains("renewal"),
                        "a fixed purchase never promises renewal"
                    );
                }
                assert_eq!(harness.delivered().await, 2);
                assert_eq!(harness.chain.foreign_money_calls(), 0);
                harness.shutdown().await;
            }
        }
    }
}

#[tokio::test]
async fn verification_debt_is_not_reported_as_exhaustion() {
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        for subscription in [false, true] {
            let harness = weekly_route_harness_gated(
                WEEK_QUOTA - 1,
                subscription,
                SUB_WEEK_LEN.as_secs(),
                UNCONSTRAINED_UPSTREAM,
                ContentGate::probe(
                    "dexdo-mock".to_string(),
                    probe_models(
                        "identity probe",
                        "https://reference.invalid/v1",
                        "DEXDO_FIXTURE_ABSENT_KEY",
                    ),
                ),
                crate::seller::UpstreamConfig::Mock,
            )
            .await;
            let (status, body) = harness.ask_full(path, 1, "", false).await;
            assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert_refusal(
                &body,
                "verification_budget_insufficient",
                "operator_action",
                path,
            );
            assert_eq!(harness.delivered().await, 0);
            assert_eq!(harness.remaining().await, 1);
            assert_eq!(harness.chain.foreign_money_calls(), 0);
            harness.shutdown().await;
        }
    }
}

#[tokio::test]
async fn completed_verification_can_consume_the_whole_request_grant() {
    const REFERENCE_KEY: &str = "DEXDO_FIXTURE_1450_REFERENCE_KEY";
    std::env::set_var(REFERENCE_KEY, "test-key");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let reference = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            drop(socket);
        }
    });
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        let harness = weekly_route_harness_gated(
            WEEK_QUOTA - u128::from(FULL_VERIFICATION_BILLABLE),
            false,
            SUB_WEEK_LEN.as_secs(),
            UNCONSTRAINED_UPSTREAM,
            ContentGate::probe(
                "dexdo-mock".into(),
                probe_models(
                    "identity probe",
                    &format!("http://{address}"),
                    REFERENCE_KEY,
                ),
            ),
            crate::seller::UpstreamConfig::Mock,
        )
        .await;
        let (status, body) = harness.ask_full(path, 1, "", false).await;
        assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_refusal(&body, "verification_grant_consumed", "retry", path);
        let deal = harness.deals.current().await.unwrap();
        assert_eq!(deal.content_gate.outstanding_verification_tokens(), 0);
        assert_eq!(harness.delivered().await, FULL_VERIFICATION_BILLABLE);
        let (status, body) = harness.ask_full(path, 1, "", false).await;
        assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE);
        assert_refusal(&body, "deal_budget_exhausted", "new_purchase", path);
        assert_eq!(harness.delivered().await, FULL_VERIFICATION_BILLABLE);
        harness.shutdown().await;
    }
    reference.abort();
    let _ = reference.await;
    std::env::remove_var(REFERENCE_KEY);
}

#[tokio::test]
async fn initialization_codes_survive_http_and_message_changes() {
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        for (cause, code, action) in [
            (
                ConsumerErrorCode::OrderUnavailable,
                "order_unavailable",
                "retry",
            ),
            (
                ConsumerErrorCode::DealNotOpened,
                "deal_not_opened",
                "read_only_reconciliation",
            ),
            (
                ConsumerErrorCode::InvalidBuyTicks,
                "invalid_buy_ticks",
                "change_request",
            ),
        ] {
            let initializer: DealInitializer = Arc::new(move || {
                Box::pin(async move {
                    Err(DealInitError::with_code(
                        cause,
                        "changed diagnostic wording",
                    ))
                })
            });
            let state = ApiState::lazy(
                Arc::new(Buyer::generate()),
                "dexdo-mock".to_string(),
                initializer,
                MATCH_OPEN_TIMEOUT,
            );
            let (addr, task) = serve(
                "127.0.0.1:0".parse().unwrap(),
                state,
                std::future::pending(),
            )
            .await
            .unwrap();
            let body = if path == "/v1/responses" {
                serde_json::json!({"model":"dexdo-mock", "input":"hello", "max_output_tokens":1})
            } else {
                serde_json::json!({"model":"dexdo-mock", "messages":[{"role":"user","content":"hello"}], "max_tokens":1})
            };
            let response = reqwest::Client::new()
                .post(format!("http://{addr}{path}"))
                .json(&body)
                .send()
                .await
                .unwrap();
            let expected = if path != "/v1/messages" && cause == ConsumerErrorCode::InvalidBuyTicks
            {
                400
            } else {
                503
            };
            assert_eq!(response.status().as_u16(), expected);
            assert!(response.headers().contains_key(REQUEST_ID_HEADER));
            assert_refusal(&response.text().await.unwrap(), code, action, path);
            task.abort();
            let _ = task.await;
        }
    }
}

/// the background deal observer, not the request, reads the unopened state and closes
/// serving; every request after it is refused before any provider request.
#[tokio::test]
async fn funded_never_opened_is_typed_before_any_provider_request() {
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        let harness = weekly_route_harness(0, false).await;
        harness.chain.snapshot.lock().unwrap().state.opened = false;
        observe_deal(&harness.deals).await;
        let (status, body) = harness.ask_full(path, 1, "", false).await;
        assert_eq!(status, reqwest::StatusCode::GONE, "{body}");
        assert_refusal(&body, "deal_session_closed", "operator_action", path);
        let diagnostic: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(diagnostic["error"]["closure"]["category"], "deal_not_open");
        assert_eq!(diagnostic["error"]["recovery_state"], "not_attempted");
        assert_eq!(harness.delivered().await, 0);
        assert_eq!(harness.chain.foreign_money_calls(), 0);
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn ambiguous_purchase_keeps_its_reconciliation_anchor() {
    let error = DealInitError::with_reconciliation(
        "changed wording",
        BuyerSubmitReconciliation {
            submit_identity: "pending-submit".into(),
            recovery_anchor: BuyerSubmitRecoveryAnchor {
                order_id: 1,
                token_contract: "tc".into(),
            },
            state: BuyerSubmitReconciliationState::FreshUnresolved,
            origin: BuyerSubmitReconciliationOrigin::FreshSubmit,
        },
    );
    for anthropic in [false, true] {
        let response = error.response(anthropic);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "purchase_reconciliation_required");
        assert_eq!(body["error"]["recovery_action"], "read_only_reconciliation");
        assert_eq!(
            body["error"]["submit_reconciliation"]["recovery_anchor"]["order_id"],
            "1"
        );
    }
}

#[test]
fn backpressure_uses_metadata_instead_of_diagnostic_text() {
    for diagnostic in ["deal_busy", "deal_budget_exhausted"] {
        let legacy = anyhow::Error::new(tonic::Status::resource_exhausted(diagnostic));
        assert_eq!(
            capacity_rejection(&legacy).code,
            ConsumerErrorCode::DealCapacityUnavailable
        );
    }
    let mut busy = tonic::Status::resource_exhausted("unrelated wording");
    busy.metadata_mut()
        .insert("dexdo-error-code", "deal_busy".parse().unwrap());
    assert_eq!(
        capacity_rejection(&anyhow::Error::new(busy)).code,
        ConsumerErrorCode::DealBusy
    );
}

#[tokio::test]
async fn capacity_2155_spent_seller_budget_is_not_a_temporary_retry() {
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        for stream in [false, true] {
            for (verify, renewal) in [(false, false), (false, true), (true, false), (true, true)] {
                let content_gate = if verify {
                    ContentGate::probe(
                        "dexdo-mock".into(),
                        probe_models(
                            "identity probe",
                            "https://reference.invalid/v1",
                            "DEXDO_FIXTURE_ABSENT_KEY",
                        ),
                    )
                } else {
                    ContentGate::skip()
                };
                let harness = weekly_route_harness_with_seller_shape(
                    WeeklyRouteScenario {
                        claimed: WEEK_QUOTA,
                        subscription: false,
                        expires_in: SUB_WEEK_LEN.as_secs(),
                        upstream_tokens: 1,
                        content_gate,
                        upstream: crate::seller::UpstreamConfig::Mock,
                        failure_policy: BuyerApiFailurePolicy::default(),
                        lifetime: SessionLifetimePolicy::Preserve,
                    },
                    Some(dexdo_core::DealSubscription {
                        deal_flags: 0,
                        sub_weeks: 0,
                        week_index: 0,
                        tokens_per_week: WEEK_QUOTA,
                        funded_tokens: WEEK_QUOTA,
                        tokens_paid: 0,
                        period_start: 0,
                        week_base_tokens: 0,
                    }),
                    None,
                    renewal,
                )
                .await;
                let deal = harness.deals.current().await.unwrap();
                // The buyer's local view can lag accepted seller charges, including before B8/B7.
                deal.token_ceiling
                    .store(WEEK_QUOTA as u64, Ordering::SeqCst);
                if verify {
                    assert_eq!(
                        crate::buyer::verify::default_probe(
                            "dexdo-mock",
                            deal.content_gate.models().unwrap()
                        )
                        .as_deref(),
                        Some("identity probe")
                    );
                }
                for _ in 0..2 {
                    let calls = harness.seller.calls();
                    let response = harness.send_full(path, 1, "", stream).await;
                    let request_id = response.headers()[REQUEST_ID_HEADER]
                        .to_str()
                        .unwrap()
                        .to_string();
                    assert!(!request_id.is_empty());
                    assert_eq!(
                        response.status(),
                        reqwest::StatusCode::SERVICE_UNAVAILABLE,
                        "{path}, stream={stream}, verify={verify}, renewal={renewal}"
                    );
                    assert_eq!(
                        response.headers()["proxy-status"],
                        "dexdo-seller; error=connection_limit_reached, dexdo-buyer"
                    );
                    for header in ["retry-after", "retry-after-ms", "dexdo-limit"] {
                        assert!(!response.headers().contains_key(header));
                    }
                    let body = response.text().await.unwrap();
                    let (code, action) = if renewal {
                        ("renewal_pending", "retry_with_backoff")
                    } else {
                        ("deal_budget_exhausted", "new_purchase")
                    };
                    assert_refusal(&body, code, action, path);
                    // Exactly one authenticated seller stream was refused, before an answer or charge.
                    assert_eq!(harness.seller.calls(), calls + 2);
                    let stage = tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            let stage = harness
                                .deliveries
                                .lock()
                                .unwrap()
                                .iter()
                                .find(|delivery| delivery.request_id == request_id)
                                .map(|delivery| delivery.failure_stage);
                            if let Some(stage) = stage {
                                break stage;
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                    assert_eq!(
                        stage,
                        Some(if verify {
                            "content_verification"
                        } else {
                            "upstream_open"
                        })
                    );
                    let current = harness.deals.current().await.unwrap();
                    assert_eq!(current.route.token_contract, deal.route.token_contract);
                    assert!(Arc::ptr_eq(&deal.session, &current.session));
                    assert!(!deal.session.is_closed());
                    assert_eq!(deal.remaining_tokens(), WEEK_QUOTA as u64);
                    assert_eq!(deal.billable_tokens(), 0);
                    assert_eq!(
                        deal.content_gate.outstanding_verification_tokens(),
                        if verify { VERIFICATION_DEBT } else { 0 }
                    );
                    assert_eq!(
                        harness.seller.billed_tokens(&deal.route.token_contract),
                        WEEK_QUOTA as u64
                    );
                    assert_eq!(harness.chain.foreign_money_calls(), 0);
                    assert_eq!(harness.chain.settle_calls(), 0);
                    assert_eq!(harness.chain.bookings(), 0);
                    assert_eq!(harness.chain.dispute_calls(), 0);
                }
                harness.shutdown().await;
            }
        }
    }
}

#[tokio::test]
async fn busy_request_does_not_spend_or_close_the_shared_deal() {
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        let harness = weekly_route_harness(0, false).await;
        harness
            .seller
            .set_concurrency(std::num::NonZeroU32::new(1).unwrap());
        // Holding the first frame also stalls a response larger than both production channels,
        // so the seller's slot stays occupied without depending on a sleep or elapsed-time check.
        let mut first = harness
            .send_full(path, 256, "DEXDO_FIXTURE_HOLD_SHARED_RESPONSE", true)
            .await;
        assert_eq!(first.status(), reqwest::StatusCode::OK);
        assert!(first.chunk().await.unwrap().is_some());
        let before = harness.remaining().await;
        let response = harness.send_full(path, 1, "", false).await;
        assert_eq!(
            response.headers()["retry-after"],
            dexdo_core::params::CAPACITY_RETRY_DEFAULT
                .as_secs()
                .to_string()
        );
        assert_eq!(
            response.headers()["retry-after-ms"],
            dexdo_core::params::CAPACITY_RETRY_DEFAULT
                .as_millis()
                .to_string()
        );
        assert!(!response.headers().contains_key("dexdo-limit"));
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_refusal(&body, "deal_busy", "retry_with_backoff", path);
        assert_eq!(harness.remaining().await, before);
        assert_eq!(harness.chain.foreign_money_calls(), 0);
        assert!(!harness.deals.current().await.unwrap().session.is_closed());
        harness.seller.release_delayed_eof();
        let body = first.text().await.unwrap();
        assert!(!body.contains("\"finish_reason\":\"error\""), "{body}");
        let (status, body) = harness.ask_full(path, 1, "", false).await;
        assert_eq!(
            status,
            reqwest::StatusCode::OK,
            "capacity is usable again: {body}"
        );
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn renewal_guidance_requires_a_renewal_enabled_route() {
    let harness = weekly_route_harness(WEEK_QUOTA, false).await;
    let active = harness.deals.current().await.unwrap();
    let initializer: DealInitializer = Arc::new(|| {
        Box::pin(async { panic!("rendering a budget refusal must never initiate a BUY") })
    });
    for (mode, lazy_replacement, renewal_enabled) in [
        ("fixed", false, false),
        ("on-demand", true, true),
        ("proactive", false, true),
        ("replacement without renewal authorization", true, false),
    ] {
        let mut state = if lazy_replacement {
            ApiState::recoverable_lazy_with_active(
                harness.buyer.clone(),
                "dexdo-mock".into(),
                active.clone(),
                initializer.clone(),
                MATCH_OPEN_TIMEOUT,
            )
        } else {
            ApiState::single_deal(harness.buyer.clone(), "dexdo-mock".into(), active.clone())
        };
        state.renewal_enabled = renewal_enabled;
        for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
            let (status, body) = ask_router(state.clone(), path).await;
            assert_eq!(
                status,
                http::StatusCode::SERVICE_UNAVAILABLE,
                "{mode}: {body}"
            );
            let (code, action) = if renewal_enabled {
                ("renewal_pending", "retry_with_backoff")
            } else {
                ("deal_budget_exhausted", "new_purchase")
            };
            assert_refusal(&body, code, action, path);
        }
    }
    assert_eq!(harness.chain.foreign_money_calls(), 0);
    harness.shutdown().await;
}

async fn ask_router(state: ApiState, path: &str) -> (http::StatusCode, String) {
    use tower::ServiceExt;
    let body = if path == "/v1/responses" {
        serde_json::json!({"model":"dexdo-mock", "input":"hello", "max_output_tokens":1})
    } else {
        serde_json::json!({"model":"dexdo-mock", "messages":[{"role":"user","content":"hello"}], "max_tokens":1})
    };
    let response = router(state)
        .oneshot(
            http::Request::post(path)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn assert_trial_limit(harness: &WeeklyRouteHarness, path: &str) {
    let chain_calls = (harness.chain.settle_calls(), harness.chain.reads());
    let seller_calls = harness.seller.calls();
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        harness.send_full(path, 1, "", false),
    )
    .await
    .expect("a spent trial must reply without waiting for reconciliation");
    assert_eq!(response.headers()["dexdo-limit"], "onchain_deal_limit");
    let delay = dexdo_core::params::CAPACITY_RETRY_DEFAULT.as_millis();
    assert_eq!(response.headers()["retry-after-ms"], delay.to_string());
    assert_eq!(
        response.headers()["retry-after"],
        delay.div_ceil(1000).max(1).to_string()
    );
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_refusal(
        &body,
        "onchain_deal_limit",
        "retry_after_reconciliation",
        path,
    );
    assert_eq!(
        (harness.chain.settle_calls(), harness.chain.reads()),
        chain_calls
    );
    assert_eq!(harness.seller.calls(), seller_calls);
}

async fn trial_ceiling_refusal_then_readmission(subscription: bool, hold_refresh: bool) {
    let trial = u64::try_from(dexdo_core::TICK_SIZE).unwrap();
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        let harness = weekly_route_harness(0, subscription).await;
        let deal = harness.deals.current().await.unwrap();
        let token_contract = deal.route.token_contract.clone();
        let week = harness.chain.week_index();
        let mut request = deal.begin_request(unix_now_secs());
        let RouteBudget::Admitted(reservation) = deal.admit_with_probe_observation(false).await
        else {
            panic!("the canonical trial tick must be available");
        };
        assert_eq!(reservation.granted, trial);
        request.hold(reservation);
        request
            .record_billing(&deal, BillingUsage::new(0, trial, None).unwrap())
            .unwrap();
        drop(request);
        let refresh_in_progress = if hold_refresh {
            Some(deal.weekly.as_ref().unwrap().refresh_lock.lock().await)
        } else {
            None
        };
        harness
            .chain
            .block_snapshot_reads
            .store(subscription && !hold_refresh, Ordering::SeqCst);
        assert_trial_limit(&harness, path).await;
        harness
            .chain
            .block_snapshot_reads
            .store(false, Ordering::SeqCst);
        assert_eq!(deal.billable_tokens(), trial);
        assert!(!deal.session.is_closed());
        harness.chain.accepts_probe();
        observe_deal(&harness.deals).await;
        if hold_refresh {
            assert_trial_limit(&harness, path).await;
        }
        drop(refresh_in_progress);
        let (status, body) = harness.ask_full(path, 1, "", false).await;
        assert_eq!(status, reqwest::StatusCode::OK, "{body}");
        assert!(deal.billable_tokens() > trial);
        assert_eq!(
            harness.deals.current().await.unwrap().route.token_contract,
            token_contract
        );
        assert_eq!(harness.chain.week_index(), week);
        assert_eq!(harness.chain.bookings(), 0);
        assert_eq!(harness.chain.foreign_money_calls(), 0);
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn ordinary_trial_ceiling_waits_for_acceptance_without_new_purchase() {
    trial_ceiling_refusal_then_readmission(false, false).await;
}

#[tokio::test]
async fn weekly_trial_ceiling_waits_for_acceptance_without_new_week() {
    trial_ceiling_refusal_then_readmission(true, true).await;
}

#[tokio::test]
async fn spent_weekly_trial_with_free_refresh_lock_rejects_before_rpc() {
    trial_ceiling_refusal_then_readmission(true, false).await;
}

#[tokio::test]
async fn minimum_weekly_quota_is_truly_exhausted_even_before_acceptance() {
    let trial = u64::try_from(dexdo_core::TICK_SIZE).unwrap();
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        let harness = weekly_route_harness_before_probe(SUB_WEEK_LEN.as_secs()).await;
        let deal = harness.deals.current().await.unwrap();
        {
            let mut snapshot = harness.chain.snapshot.lock().unwrap();
            snapshot.subscription.tokens_per_week = dexdo_core::TICK_SIZE;
            snapshot.subscription.funded_tokens =
                dexdo_core::TICK_SIZE * u128::from(dexdo_core::SUBSCRIPTION_WEEKS);
        }
        deal.token_ceiling.store(trial, Ordering::SeqCst);
        let mut request = deal.begin_request(unix_now_secs());
        let RouteBudget::Admitted(reservation) = deal.admit_with_probe_observation(false).await
        else {
            panic!("the whole minimum weekly quota is available");
        };
        request.hold(reservation);
        request
            .record_billing(&deal, BillingUsage::new(0, trial, None).unwrap())
            .unwrap();
        drop(request);
        for accepted in [false, true] {
            if accepted {
                harness.chain.accepts_probe();
            }
            let (status, body) = harness.ask_full(path, 1, "", false).await;
            assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert_refusal(
                &body,
                "subscription_budget_exhausted",
                "wait_for_next_cycle",
                path,
            );
            assert_eq!(deal.billable_tokens(), trial);
            assert_eq!(harness.chain.week_index(), 0);
            assert_eq!(harness.chain.bookings(), 0);
            assert_eq!(harness.chain.foreign_money_calls(), 0);
        }
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn terminal_and_unconfirmed_subscription_states_are_not_weekly_exhaustion() {
    for terminal in [false, true] {
        let harness = weekly_route_harness(WEEK_QUOTA, true).await;
        if terminal {
            harness.chain.disputes_while_booking();
        } else {
            harness.chain.chain_crosses_boundaries(1);
            harness.chain.stale_reads.store(1, Ordering::SeqCst);
        }
        let (status, body) = harness.ask_full("/v1/responses", 1, "", false).await;
        assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE, "{body}");
        let (code, action) = if terminal {
            ("subscription_terminal", "operator_action")
        } else {
            ("subscription_state_unavailable", "read_only_reconciliation")
        };
        assert_refusal(&body, code, action, "/v1/responses");
        assert_eq!(harness.chain.foreign_money_calls(), 0);
        harness.shutdown().await;
    }
}
