use super::pass_through_2176::{client_request, harness, provider, send};
use super::*;
use crate::proxy_status::NAME;

#[tokio::test]
async fn provider_http_failures_preserve_two_lower_records_on_every_consumer_path() {
    for (path, native) in [
        ("/v1/chat/completions", false),
        ("/v1/responses", false),
        ("/v1/messages", true),
    ] {
        for stream in [false, true] {
            for code in [400, 429, 503, 401, 403] {
                let (upstream, _, task) = provider(native).await;
                let route = harness(upstream).await;
                let mut request = client_request(path, stream);
                request["x_fixture_status"] = serde_json::json!(code);
                request["x_fixture_proxy_status"] = serde_json::json!(true);
                let response = send(&route, path, &[], &request).await;
                let seller = if matches!(code, 401 | 403) {
                    "dexdo-seller; error=proxy_configuration_error".to_string()
                } else {
                    format!("dexdo-seller; received-status={code}")
                };
                assert_eq!(response.headers()[NAME], format!("provider-edge; error=connection_limit_reached, provider-router; received-status=429, {seller}, dexdo-buyer"), "{path} stream={stream}");
                assert_eq!(
                    response.status().as_u16(),
                    if code == 401 || code == 403 {
                        502
                    } else {
                        code
                    }
                );
                response.bytes().await.unwrap();
                route.shutdown().await;
                task.abort();
            }
        }
    }
}

#[tokio::test]
async fn successful_answers_have_no_proxy_status_and_read_errors_keep_the_seller_cause() {
    for (path, native) in [
        ("/v1/chat/completions", false),
        ("/v1/responses", false),
        ("/v1/messages", true),
    ] {
        let (upstream, _, task) = provider(native).await;
        let route = harness(upstream).await;
        for stream in [false, true] {
            let response = send(&route, path, &[], &client_request(path, stream)).await;
            assert_eq!(response.status().as_u16(), 200);
            assert!(!response.headers().contains_key(NAME));
            response.bytes().await.unwrap();
        }
        let mut request = client_request(path, false);
        request["x_fixture_status"] = serde_json::json!(503);
        request["x_fixture_truncate"] = serde_json::json!(true);
        request["x_fixture_proxy_status"] = serde_json::json!(true);
        let response = send(&route, path, &[], &request).await;
        assert_eq!(response.status().as_u16(), 502);
        assert_eq!(
            response.headers()[NAME],
            "provider-edge; error=connection_limit_reached, provider-router; received-status=429, dexdo-seller; error=connection_terminated, dexdo-buyer"
        );
        response.bytes().await.unwrap();
        route.shutdown().await;
        task.abort();
    }
}

#[tokio::test]
async fn seller_auth_refusal_reaches_buyer_over_real_pinned_tls() {
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        let route = harness(crate::seller::UpstreamConfig::Mock).await;
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let mut state = direct_state_with_deliveries(&route, events);
        // Use the production service: the adversarial fixture authenticates on its own first.
        let seller = crate::seller::start_gateway("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let mut deal = route.deals.current().await.unwrap();
        seller
            .state
            .auth
            .register(&deal.route.token_contract, route.buyer.note.pubkey());
        deal.route.handover = Handover {
            endpoint: format!("https://{}", seller.listen_addr),
            tls_fingerprint: seller.tls_fingerprint.clone(),
        };
        state.deals = Arc::new(RouteManager::new(deal));
        // The real gateway knows the deal's buyer, so another note cannot authorize a request.
        state.buyer = Arc::new(Buyer::from_note(
            Arc::new(dexdo_core::LocalNote::generate()),
        ));
        let (addr, task) = serve(
            "127.0.0.1:0".parse().unwrap(),
            state,
            std::future::pending::<()>(),
        )
        .await
        .unwrap();
        let response = reqwest::Client::new()
            .post(format!("http://{addr}{path}"))
            .json(&client_request(path, false))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::BAD_GATEWAY);
        assert_eq!(
            response.headers()[NAME],
            "dexdo-seller; error=http_request_denied, dexdo-buyer"
        );
        assert_eq!(route.chain.foreign_money_calls(), 0);
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        println!(
            "2303 auth-refusal {path}: HTTP {} Proxy-Status: {}",
            response.status(),
            response.headers()[NAME].to_str().unwrap()
        );
        response.bytes().await.unwrap();
        task.abort();
        seller.server_task.abort();
        route.shutdown().await;
    }
}

#[tokio::test]
async fn local_closed_deal_and_budget_refusals_name_only_the_buyer() {
    let route = harness(crate::seller::UpstreamConfig::Mock).await;
    let deal = route.deals.current().await.unwrap();
    deal.session
        .close_local_api(ClosureCategory::PlannedShutdown, None);
    let response = send(
        &route,
        "/v1/chat/completions",
        &[],
        &client_request("/v1/chat/completions", false),
    )
    .await;
    assert_eq!(response.status().as_u16(), 410);
    assert_eq!(
        response.headers()[NAME],
        "dexdo-buyer; error=http_request_denied"
    );
    for anthropic in [false, true] {
        let response = ConsumerError::new(ConsumerErrorCode::DealBudgetExhausted, "no budget")
            .response(http::StatusCode::SERVICE_UNAVAILABLE, anthropic);
        assert_eq!(
            response.headers()[NAME],
            "dexdo-buyer; error=http_request_denied"
        );
    }
    route.shutdown().await;
}

#[test]
fn seller_stream_errors_keep_their_origin_and_local_protocol_errors_name_buyer() {
    use super::super::stream::StreamError;
    for error in [
        StreamError::Upstream(crate::proxy_status::seller_error(
            tonic::Status::unavailable("provider"),
            "http_response_timeout",
        )),
        StreamError::AnswerInterrupted(crate::proxy_status::seller_error(
            tonic::Status::data_loss("provider"),
            "http_protocol_error",
        )),
        StreamError::Interrupted(crate::proxy_status::seller_error(
            tonic::Status::data_loss("provider"),
            "connection_terminated",
        )),
    ] {
        let response = error.proxy_response(Response::default());
        let value = response.headers()[NAME].to_str().unwrap();
        assert!(value.starts_with("dexdo-seller; error="));
        assert!(value.ends_with(", dexdo-buyer"));
        assert!(!value.contains("dexdo-buyer; error="));
    }
    let error = StreamError::protocol_error("invalid answer");
    assert_eq!(
        error.proxy_response(Response::default()).headers()[NAME],
        "dexdo-buyer; error=http_protocol_error"
    );
    let error = StreamError::Interrupted(tonic::Status::unavailable("transport after usage"));
    assert_eq!(
        error.proxy_response(Response::default()).headers()[NAME],
        "dexdo-buyer"
    );
    let error = StreamError::AnswerInterrupted(tonic::Status::unavailable("transport"));
    assert_eq!(
        error.proxy_response(Response::default()).headers()[NAME],
        "dexdo-buyer"
    );
}

#[tokio::test]
async fn seller_dial_failures_report_the_actual_refusal_and_certificate_cause() {
    for wrong_pin in [false, true] {
        let route = harness(crate::seller::UpstreamConfig::Mock).await;
        let mut deal = route.deals.current().await.unwrap();
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let mut state = direct_state_with_deliveries(&route, events);
        let mut handover = deal.route.handover.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        if wrong_pin {
            handover.tls_fingerprint = "00".repeat(32);
        } else {
            handover.endpoint = format!("https://{}", listener.local_addr().unwrap());
        }
        drop(listener);
        deal.route.handover = handover;
        state.deals = Arc::new(RouteManager::new(deal));
        let response =
            direct_consumer_response(state, "/v1/chat/completions", 4, "dial failure", false).await;
        assert_eq!(
            response.headers()[NAME],
            if wrong_pin {
                "dexdo-buyer; error=tls_certificate_error"
            } else {
                "dexdo-buyer; error=connection_refused"
            }
        );
        route.shutdown().await;
    }
}

#[tokio::test]
async fn seller_configuration_and_connection_failures_reach_the_client() {
    for missing_key in [true, false] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let upstream = crate::seller::UpstreamConfig::OpenAi(crate::seller::OpenAiConfig {
            base_url,
            frame_model: "dexdo-mock".into(),
            model: "dexdo-mock".into(),
            api_key_env: if missing_key {
                "DEXDO_2303_MISSING_FIXTURE_KEY"
            } else {
                "PATH"
            }
            .into(),
            ..Default::default()
        });
        assert!(std::env::var_os("DEXDO_2303_MISSING_FIXTURE_KEY").is_none());
        let route = harness(upstream).await;
        let response = send(
            &route,
            "/v1/chat/completions",
            &[],
            &client_request("/v1/chat/completions", false),
        )
        .await;
        let kind = if missing_key {
            "proxy_configuration_error"
        } else {
            "connection_refused"
        };
        assert_eq!(response.status().as_u16(), 502);
        assert_eq!(
            response.headers()[NAME],
            format!("dexdo-seller; error={kind}, dexdo-buyer")
        );
        response.bytes().await.unwrap();
        route.shutdown().await;
    }
}

#[tokio::test]
async fn buyer_rejects_empty_visible_output_and_model_mismatch_with_its_own_protocol_record() {
    for scammer in [false, true] {
        let route = harness(if scammer {
            crate::seller::UpstreamConfig::MockScammer
        } else {
            crate::seller::UpstreamConfig::Mock
        })
        .await;
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let state = direct_state_with_deliveries(&route, events);
        let response = direct_consumer_response(
            state,
            "/v1/chat/completions",
            4,
            if scammer {
                "wrong model"
            } else {
                "DEXDO_FIXTURE_REASONING_ONLY"
            },
            false,
        )
        .await;
        assert_eq!(response.status(), http::StatusCode::BAD_GATEWAY);
        assert_eq!(
            response.headers()[NAME],
            "dexdo-buyer; error=http_protocol_error"
        );
        route.shutdown().await;
    }
}

#[tokio::test]
async fn error_provenance_never_relays_a_seller_key_in_provider_headers() {
    for code in [401, 429] {
        let (upstream, _, task) = provider(false).await;
        let route = harness(upstream).await;
        let mut request = client_request("/v1/chat/completions", false);
        request["x_fixture_status"] = serde_json::json!(code);
        request["x_fixture_proxy_key_echo"] = serde_json::json!(true);
        let response = send(&route, "/v1/chat/completions", &[], &request).await;
        assert_eq!(
            response.headers()[NAME],
            "dexdo-seller; error=http_protocol_error, dexdo-buyer"
        );
        for value in response.headers().values() {
            assert!(!value
                .as_bytes()
                .windows(b"seller-fixture-key".len())
                .any(|part| part == b"seller-fixture-key"));
        }
        assert!(!response
            .text()
            .await
            .unwrap()
            .contains("seller-fixture-key"));
        route.shutdown().await;
        task.abort();
    }
}

#[tokio::test]
async fn legacy_open_status_is_relayed_and_streamed_200_has_no_new_record() {
    for (marker, stream) in [
        ("DEXDO_FIXTURE_CUT_AT_OPEN", false),
        ("DEXDO_FIXTURE_ERROR_BEFORE_USAGE", true),
    ] {
        let route = harness(crate::seller::UpstreamConfig::Mock).await;
        let mut request = client_request("/v1/chat/completions", stream);
        request["messages"][0]["content"] = serde_json::json!(marker);
        let response = send(&route, "/v1/chat/completions", &[], &request).await;
        if stream {
            assert_eq!(response.status().as_u16(), 200);
            assert!(!response.headers().contains_key(NAME));
        } else {
            assert_eq!(response.status().as_u16(), 502);
            assert_eq!(response.headers()[NAME], "dexdo-buyer");
        }
        response.bytes().await.unwrap();
        route.shutdown().await;
    }
}
