//! Review regressions: real TLS distinguishes remote statuses from physical transport loss.
use super::*;
use crate::proxy_status::NAME;
use crate::seller::tls::GatewayTls;
use dexdo_proto::{
    BillingUsage, Challenge, ChallengeRequest, Gateway, GatewayServer, Header, ResponseHead,
    StreamFrame, StreamRequest,
};
use std::pin::Pin;
use tokio_stream::{wrappers::TcpListenerStream, Stream};
use tonic::{Request as GrpcRequest, Response as GrpcResponse, Status};

type ReplyStream = Pin<Box<dyn Stream<Item = Result<StreamFrame, Status>> + Send>>;
#[derive(Clone)]
enum Reply {
    Status(tonic::Code, bool),
    Frames(Vec<StreamFrame>),
    Disconnect(Arc<tokio::sync::Notify>),
}
struct LegacyGateway(Reply);
#[tonic::async_trait]
impl Gateway for LegacyGateway {
    async fn get_challenge(
        &self,
        request: GrpcRequest<ChallengeRequest>,
    ) -> Result<GrpcResponse<Challenge>, Status> {
        Ok(GrpcResponse::new(Challenge {
            nonce: vec![7; 32],
            token_contract: request.into_inner().token_contract,
            api_paths: vec![
                "/v1/chat/completions".into(),
                "/v1/responses".into(),
                "/v1/messages".into(),
            ],
        }))
    }
    type OpenStreamStream = ReplyStream;
    async fn open_stream(
        &self,
        _: GrpcRequest<StreamRequest>,
    ) -> Result<GrpcResponse<ReplyStream>, Status> {
        match self.0.clone() {
            Reply::Status(code, before_head) => {
                let error = Status::new(code, "legacy server refusal");
                if before_head {
                    Ok(GrpcResponse::new(Box::pin(tokio_stream::once(Err(error)))))
                } else {
                    Err(error)
                }
            }
            Reply::Frames(frames) => Ok(GrpcResponse::new(Box::pin(tokio_stream::iter(
                frames.into_iter().map(Ok),
            )))),
            Reply::Disconnect(cut) => {
                cut.notify_one();
                std::future::pending().await
            }
        }
    }
}
struct LegacySeller {
    address: SocketAddr,
    fingerprint: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for LegacySeller {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn legacy_seller(reply: Reply) -> LegacySeller {
    use tonic::transport::{Identity, Server, ServerTlsConfig};
    let tls = GatewayTls::generate().unwrap();
    crate::seller::tls::ensure_crypto_provider();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let config = ServerTlsConfig::new().identity(Identity::from_pem(&tls.cert_pem, &tls.key_pem));
    let server = Server::builder()
        .tls_config(config)
        .unwrap()
        .add_service(GatewayServer::new(LegacyGateway(reply)));
    let task = tokio::spawn(async move {
        server
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap()
    });
    LegacySeller {
        address,
        fingerprint: tls.fingerprint,
        task,
    }
}
async fn state_for_seller(
    route: &WeeklyRouteHarness,
    seller: &LegacySeller,
    address: SocketAddr,
) -> ApiState {
    let mut deal = route.deals.current().await.unwrap();
    // Isolate OpenStream from capability lookup. B8-specific tests below warm this cache by RPC.
    route.buyer.api_paths.lock().unwrap().insert(
        deal.route.token_contract.clone(),
        vec!["/v1/chat/completions".into()],
    );
    deal.route.handover = Handover {
        endpoint: format!("https://{address}"),
        tls_fingerprint: seller.fingerprint.clone(),
    };
    ApiState::single_deal(route.buyer.clone(), "dexdo-mock".into(), deal)
}

#[tokio::test]
async fn legacy_server_statuses_at_open_and_before_head_keep_bare_buyer_record() {
    for code in [
        tonic::Code::Unavailable,
        tonic::Code::DeadlineExceeded,
        tonic::Code::DataLoss,
    ] {
        for before_head in [false, true] {
            let route =
                super::pass_through_2176::harness(crate::seller::UpstreamConfig::Mock).await;
            let seller = legacy_seller(Reply::Status(code, before_head)).await;
            let state = state_for_seller(&route, &seller, seller.address).await;
            let response =
                direct_consumer_response(state, "/v1/chat/completions", 4, "legacy", false).await;
            assert_eq!(response.status(), http::StatusCode::BAD_GATEWAY);
            assert_eq!(
                response.headers()[NAME],
                "dexdo-buyer",
                "{code:?} before_head={before_head}"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&body).contains("legacy server refusal"));
            route.shutdown().await;
        }
    }
}

#[tokio::test]
async fn physical_tls_connection_loss_is_not_a_legacy_status() {
    let route = super::pass_through_2176::harness(crate::seller::UpstreamConfig::Mock).await;
    let cut = Arc::new(tokio::sync::Notify::new());
    let seller = legacy_seller(Reply::Disconnect(cut.clone())).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = seller.address;
    // Relay actual encrypted bytes, then close both physical sockets after OpenStream arrives.
    // No tonic::Status is returned by the peer in this control.
    let proxy = tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        let mut server = tokio::net::TcpStream::connect(upstream).await.unwrap();
        tokio::select! { _ = cut.notified() => {}, _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {} }
    });
    let state = state_for_seller(&route, &seller, address).await;
    let response = tokio::time::timeout(
        dexdo_core::params::BUYER_GATEWAY_DIAL_TIMEOUT,
        direct_consumer_response(state, "/v1/chat/completions", 4, "physical cut", false),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), http::StatusCode::BAD_GATEWAY);
    assert_eq!(
        response.headers()[NAME],
        "dexdo-buyer; error=connection_terminated"
    );
    proxy.await.unwrap();
    route.shutdown().await;
}

fn lower_headers() -> Vec<Header> {
    [
        "edge; details=\"first, second\"",
        "router; received-status=200",
    ]
    .into_iter()
    .map(|value| Header {
        name: NAME.into(),
        value: value.as_bytes().to_vec(),
    })
    .collect()
}

#[tokio::test]
async fn local_refusals_append_after_received_head_records_and_success_adds_no_record() {
    for case in ["reasoning", "invalid_json", "wrong_model", "success"] {
        let route = super::pass_through_2176::harness(crate::seller::UpstreamConfig::Mock).await;
        let mut body = serde_json::json!({"model":"dexdo-mock", "choices":[{"message":{"content":"answer"},"finish_reason":"stop"}]});
        if case == "reasoning" {
            body["choices"][0]["message"] = serde_json::json!({"reasoning_content":"thinking"});
        }
        if case == "wrong_model" {
            body["model"] = serde_json::json!("other-model");
        }
        let mut frames = vec![
            StreamFrame {
                head: Some(ResponseHead {
                    status: 200,
                    headers: lower_headers(),
                }),
                ..Default::default()
            },
            StreamFrame {
                data: if case == "invalid_json" {
                    b"invalid JSON".to_vec()
                } else {
                    serde_json::to_vec(&body).unwrap()
                },
                ..Default::default()
            },
        ];
        if case != "invalid_json" {
            frames.push(StreamFrame {
                usage: Some(BillingUsage::new(1, 1, None).unwrap()),
                ..Default::default()
            });
        }
        let seller = legacy_seller(Reply::Frames(frames)).await;
        let state = state_for_seller(&route, &seller, seller.address).await;
        let response =
            direct_consumer_response(state, "/v1/chat/completions", 4, "answer", false).await;
        if case == "success" {
            assert_eq!(response.status(), http::StatusCode::OK);
            assert!(!response.headers().contains_key(NAME));
        } else {
            assert_eq!(response.status(), http::StatusCode::BAD_GATEWAY, "{case}");
            assert_eq!(response.headers()[NAME], "edge; details=\"first, second\", router; received-status=200, dexdo-buyer; error=http_protocol_error", "{case}");
        }
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        if case == "reasoning" {
            assert!(String::from_utf8_lossy(&bytes).contains("upstream produced no assistant text"));
        }
        if case == "wrong_model" {
            assert!(String::from_utf8_lossy(&bytes).contains("model identity verification failed"));
        }
        if case == "success" {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                body
            );
        }
        route.shutdown().await;
    }
}

async fn verification_route(upstream: crate::seller::UpstreamConfig) -> WeeklyRouteHarness {
    weekly_route_harness_gated_with_policy(WeeklyRouteScenario {
        claimed: PROBE_CLAIM,
        subscription: false,
        expires_in: SUB_WEEK_LEN.as_secs(),
        upstream_tokens: UNCONSTRAINED_UPSTREAM,
        content_gate: ContentGate::probe(
            "dexdo-mock".into(),
            probe_models(
                "identity probe",
                "https://reference.invalid/v1",
                "DEXDO_FIXTURE_ABSENT_KEY",
            ),
        ),
        upstream,
        failure_policy: BuyerApiFailurePolicy::default(),
        lifetime: SessionLifetimePolicy::Preserve,
    })
    .await
}

#[tokio::test]
async fn configured_b8_preserves_provider_http_provenance_and_existing_response_policy() {
    use axum::{routing::post, Router};
    for code in [429, 503] {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        let app = Router::new().route(
            "/chat/completions",
            post(move |body: axum::body::Bytes| {
                let observed = observed.clone();
                async move {
                    assert!(String::from_utf8_lossy(&body).contains("identity probe"));
                    observed.fetch_add(1, Ordering::SeqCst);
                    (
                        http::StatusCode::from_u16(code).unwrap(),
                        [(
                            "proxy-status",
                            "edge; details=\"first, second\", router; received-status=429",
                        )],
                        r#"{"error":{"message":"probe overloaded"}}"#,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let route = verification_route(crate::seller::UpstreamConfig::OpenAi(
            crate::seller::OpenAiConfig {
                base_url: format!("http://{address}"),
                model: "dexdo-mock".into(),
                frame_model: "dexdo-mock".into(),
                api_key_env: "PATH".into(),
                ..Default::default()
            },
        ))
        .await;
        let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state = direct_state_with_deliveries(&route, events);
        let response =
            direct_consumer_response(state, "/v1/chat/completions", 4, "ordinary request", false)
                .await;
        assert_eq!(response.status(), http::StatusCode::BAD_GATEWAY);
        assert_eq!(response.headers()[NAME], format!("edge; details=\"first, second\", router; received-status=429, dexdo-seller; received-status={code}, dexdo-buyer"));
        assert!(!response.headers().contains_key("retry-after"));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains(&format!("model identity verification failed (content check): the provider answered HTTP {code}:")));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            rx.recv().await.unwrap().failure_stage,
            Some("content_verification")
        );
        assert_eq!(route.delivered().await, 0);
        route.shutdown().await;
        task.abort();
    }
}

#[tokio::test]
async fn configured_b8_dial_errors_keep_transport_causes_after_capability_cache_is_warm() {
    for wrong_pin in [false, true] {
        let route = verification_route(crate::seller::UpstreamConfig::Mock).await;
        let mut deal = route.deals.current().await.unwrap();
        route
            .buyer
            .check_seller_serves(
                &deal.route.handover,
                &deal.route.token_contract,
                "/v1/chat/completions",
            )
            .await
            .unwrap();
        assert!(route
            .buyer
            .api_paths
            .lock()
            .unwrap()
            .contains_key(&deal.route.token_contract));
        let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = direct_state_with_deliveries(&route, events);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        if wrong_pin {
            deal.route.handover.tls_fingerprint = "00".repeat(32);
        } else {
            deal.route.handover.endpoint = format!("https://{}", listener.local_addr().unwrap());
        }
        drop(listener);
        state.deals = Arc::new(RouteManager::new(deal));
        let response =
            direct_consumer_response(state, "/v1/chat/completions", 4, "ordinary request", false)
                .await;
        assert_eq!(response.status(), http::StatusCode::BAD_GATEWAY);
        assert_eq!(
            response.headers()[NAME],
            if wrong_pin {
                "dexdo-buyer; error=tls_certificate_error"
            } else {
                "dexdo-buyer; error=connection_refused"
            }
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&bytes)
            .contains("model identity verification failed (content check)"));
        assert_eq!(
            rx.recv().await.unwrap().failure_stage,
            Some("content_verification")
        );
        assert_eq!(route.delivered().await, 0);
        route.shutdown().await;
    }
}
