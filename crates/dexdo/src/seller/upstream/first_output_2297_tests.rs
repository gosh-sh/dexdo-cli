//! Drive the real adapters over loopback HTTP with a manually advanced clock.
use super::*;
use crate::api_format::RequestBody;
use dexdo_core::params::{
    SellerLivenessParams, SELLER_PROVIDER_FIRST_OUTPUT_TIMEOUT_SECS,
    UPSTREAM_UNSTREAMED_RESPONSE_TIMEOUT,
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Provider {
    base_url: String,
    writes: mpsc::Sender<String>,
    connected: tokio::sync::oneshot::Receiver<()>,
    server: tokio::task::JoinHandle<()>,
    clock_guard: tokio::task::JoinHandle<()>,
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.server.abort();
        self.clock_guard.abort();
    }
}

async fn provider() -> Provider {
    // Real socket readiness must not auto-advance Tokio's paused clock to the deadline.
    let clock_guard = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let (writes, mut rx) = mpsc::channel::<String>(8);
    let (connected_tx, connected) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut bytes = [0; 4096];
        loop {
            let n = socket.read(&mut bytes).await.unwrap();
            assert_ne!(n, 0);
            request.extend_from_slice(&bytes[..n]);
            if let Some(end) = request.windows(4).position(|b| b == b"\r\n\r\n") {
                let length = std::str::from_utf8(&request[..end])
                    .unwrap()
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }
        let _ = connected_tx.send(());
        // The caller controls headers too, to prove they share the first-output deadline.
        while let Some(bytes) = rx.recv().await {
            if socket.write_all(bytes.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    Provider {
        base_url,
        writes,
        connected,
        server,
        clock_guard,
    }
}

fn upstream(
    provider: &Provider,
    format: ApiFormat,
    first_output_timeout: Duration,
    response_timeout: Duration,
) -> UpstreamConfig {
    if format == ApiFormat::Messages {
        UpstreamConfig::Anthropic(anthropic::AnthropicConfig {
            base_url: provider.base_url.clone(),
            model: "m".into(),
            frame_model: "m".into(),
            api_key_env: "PATH".into(),
            first_output_timeout,
            response_timeout,
        })
    } else {
        UpstreamConfig::OpenAi(openai::OpenAiConfig {
            base_url: provider.base_url.clone(),
            model: "m".into(),
            frame_model: "m".into(),
            api_key_env: "PATH".into(),
            first_output_timeout,
            response_timeout,
            ..Default::default()
        })
    }
}

async fn relay(
    format: ApiFormat,
    first_output_timeout: Duration,
    response_timeout: Duration,
    stream: bool,
    buyer_timeout: u64,
) -> (Provider, mpsc::Receiver<UpstreamResult>) {
    let mut provider = provider().await;
    let upstream = upstream(&provider, format, first_output_timeout, response_timeout);
    let request = ProviderRequest {
        format,
        body: RequestBody::parse(
            &serde_json::to_vec(&serde_json::json!({
                "model":"m", "messages":[{"role":"user","content":"test"}],
                "input":"test", "max_tokens":1, "stream":stream,
                "timeout":buyer_timeout, "provider_stream_first_output_timeout":buyer_timeout,
                "provider_non_stream_response_timeout":buyer_timeout,
            }))
            .unwrap(),
        )
        .unwrap(),
        headers: [
            "x-provider-stream-first-output-timeout",
            "x-provider-non-stream-response-timeout",
        ]
        .into_iter()
        .map(|name| Header {
            name: name.into(),
            value: buyer_timeout.to_string().into_bytes(),
        })
        .collect(),
    };
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move { upstream.run(request, 1, tx).await });
    (&mut provider.connected).await.unwrap();
    (provider, rx)
}

async fn headers(provider: &Provider) {
    provider
        .writes
        .send(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
                .into(),
        )
        .await
        .unwrap();
}

async fn data(rx: &mut mpsc::Receiver<UpstreamResult>, output: bool) {
    assert!(
        matches!(rx.recv().await, Some(Ok(UpstreamEvent::Data { output: value, .. })) if value == output)
    );
}

fn output(format: ApiFormat) -> &'static str {
    match format {
        ApiFormat::ChatCompletions => "data: {\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
        ApiFormat::Responses => "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
        ApiFormat::Messages => "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
    }
}

async fn start_message(
    provider: &Provider,
    rx: &mut mpsc::Receiver<UpstreamResult>,
    format: ApiFormat,
) {
    if format == ApiFormat::Messages {
        provider.writes.send("data: {\"type\":\"message_start\",\"message\":{\"model\":\"m\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n".into()).await.unwrap();
        data(rx, false).await;
    }
}

async fn finish(provider: &Provider, rx: &mut mpsc::Receiver<UpstreamResult>, format: ApiFormat) {
    let terminal = match format {
        ApiFormat::ChatCompletions => "data: {\"model\":\"m\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\ndata: [DONE]\n\n",
        ApiFormat::Responses => "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"m\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n",
        ApiFormat::Messages => "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":1}}\n\ndata: {\"type\":\"message_stop\"}\n\n",
    };
    provider.writes.send(terminal.into()).await.unwrap();
    let mut billed = false;
    while let Some(event) = rx.recv().await {
        match event.expect("stream completes without timeout") {
            UpstreamEvent::Usage(usage) => {
                assert_eq!(usage.total_tokens, 2);
                billed = true;
            }
            UpstreamEvent::Data { .. } => {}
            UpstreamEvent::Head(_) => panic!("duplicate headers"),
        }
    }
    assert!(billed);
}

const FORMATS: [ApiFormat; 3] = [
    ApiFormat::ChatCompletions,
    ApiFormat::Responses,
    ApiFormat::Messages,
];

proptest::proptest! {
    #[test]
    fn buyer_timeout_values_never_change_either_seller_budget(
        seller_seconds in 1_u64..300,
        other_seconds in 1_u64..300,
        buyer_seconds in proptest::prelude::any::<u64>(),
        format in 0_usize..FORMATS.len(),
        stream in proptest::prelude::any::<bool>(),
    ) {
        tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true)
            .build().unwrap().block_on(async {
                let timeout = Duration::from_secs(seller_seconds);
                let other = Duration::from_secs(other_seconds);
                let (first_output, response) = if stream { (timeout, other) } else { (other, timeout) };
                let (provider, mut rx) = relay(FORMATS[format], first_output, response, stream, buyer_seconds).await;
                headers(&provider).await;
                assert!(matches!(rx.recv().await, Some(Ok(UpstreamEvent::Head(_)))));
                tokio::time::advance(timeout - Duration::from_millis(1)).await;
                assert!(matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
                tokio::time::advance(Duration::from_millis(2)).await;
                let status = rx.recv().await.unwrap().err().expect("seller timeout");
                assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
                assert_eq!(status.metadata().get(crate::proxy_status::NAME).unwrap(), "dexdo-seller; error=http_response_timeout");
                assert!(status.message().contains(&format!("timeout_ms={}", timeout.as_millis())));
            });
    }
}

#[tokio::test(start_paused = true)]
async fn configured_first_output_can_follow_the_old_limit_and_stream_can_outlive_it() {
    let old = Duration::from_secs(SELLER_PROVIDER_FIRST_OUTPUT_TIMEOUT_SECS.get());
    for format in FORMATS {
        let (provider, mut rx) = relay(format, old * 2, Duration::from_secs(1), true, 1).await;
        headers(&provider).await;
        assert!(matches!(rx.recv().await, Some(Ok(UpstreamEvent::Head(_)))));
        start_message(&provider, &mut rx, format).await;
        tokio::time::advance(old + Duration::from_secs(1)).await;
        provider.writes.send(output(format).into()).await.unwrap();
        data(&mut rx, true).await;
        tokio::time::advance(old * 3).await;
        finish(&provider, &mut rx, format).await;
    }
}

#[tokio::test(start_paused = true)]
async fn buyer_fields_headers_and_keepalives_cannot_extend_the_seller_deadline() {
    let timeout = Duration::from_secs(4);
    for format in FORMATS {
        let (provider, mut rx) =
            relay(format, timeout, Duration::from_secs(1), true, u64::MAX).await;
        tokio::time::advance(timeout / 2).await;
        headers(&provider).await;
        assert!(matches!(rx.recv().await, Some(Ok(UpstreamEvent::Head(_)))));
        start_message(&provider, &mut rx, format).await;
        provider
            .writes
            .send(": keep-alive\n\n".into())
            .await
            .unwrap();
        data(&mut rx, false).await;
        tokio::time::advance(timeout / 2 + Duration::from_millis(1)).await;
        let status = rx.recv().await.unwrap().err().expect("seller timeout");
        assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
        assert_eq!(
            status.metadata().get(crate::proxy_status::NAME).unwrap(),
            "dexdo-seller; error=http_response_timeout"
        );
        assert!(dexdo_proto::is_retryable_upstream(&status));
        assert!(status.message().contains("timeout_ms=4000"));
        assert!(status.message().contains("stage=provider_first_output"));
        assert!(status
            .message()
            .contains("timeout_kind=provider_first_output"));
    }
}

#[tokio::test(start_paused = true)]
async fn response_headers_also_share_the_first_output_deadline() {
    let timeout = Duration::from_secs(2);
    let (_provider, mut rx) = relay(
        ApiFormat::ChatCompletions,
        timeout,
        Duration::from_secs(1),
        true,
        u64::MAX,
    )
    .await;
    tokio::time::advance(timeout + Duration::from_millis(1)).await;
    let status = rx.recv().await.unwrap().err().unwrap();
    assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
    assert_eq!(
        status.metadata().get(crate::proxy_status::NAME).unwrap(),
        "dexdo-seller; error=http_response_timeout"
    );
    assert!(status.message().contains("timeout_ms=2000"));
    assert!(status.message().contains("stage=provider_response_headers"));
}

#[tokio::test(start_paused = true)]
async fn non_streamed_deadline_stays_the_existing_whole_response_budget() {
    let (provider, mut rx) = relay(
        ApiFormat::ChatCompletions,
        Duration::from_secs(1),
        UPSTREAM_UNSTREAMED_RESPONSE_TIMEOUT,
        false,
        9999,
    )
    .await;
    headers(&provider).await;
    assert!(matches!(rx.recv().await, Some(Ok(UpstreamEvent::Head(_)))));
    tokio::time::advance(UPSTREAM_UNSTREAMED_RESPONSE_TIMEOUT - Duration::from_secs(1)).await;
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    tokio::time::advance(Duration::from_secs(2)).await;
    let status = rx.recv().await.unwrap().err().unwrap();
    assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
    assert_eq!(
        status.metadata().get(crate::proxy_status::NAME).unwrap(),
        "dexdo-seller; error=http_response_timeout"
    );
    assert!(status.message().contains(&format!(
        "timeout_ms={}",
        UPSTREAM_UNSTREAMED_RESPONSE_TIMEOUT.as_millis()
    )));
    assert!(status.message().contains("stage=provider_response_body"));
}

fn whole_response(format: ApiFormat) -> String {
    let value = match format {
        ApiFormat::ChatCompletions => serde_json::json!({
            "model":"m", "choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2},
        }),
        ApiFormat::Responses => serde_json::json!({
            "model":"m", "status":"completed",
            "output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],
            "usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2},
        }),
        ApiFormat::Messages => serde_json::json!({
            "model":"m", "type":"message", "content":[{"type":"text","text":"ok"}],
            "stop_reason":"end_turn", "usage":{"input_tokens":1,"output_tokens":1},
        }),
    };
    value.to_string()
}

fn chunk(body: &str) -> String {
    format!("{:x}\r\n{body}\r\n", body.len())
}

async fn whole_response_headers(provider: &Provider, partial_body: &str) {
    provider
        .writes
        .send(format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n{}",
        if partial_body.is_empty() { String::new() } else { chunk(partial_body) },
    ))
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn configured_non_stream_response_can_finish_after_the_old_limit() {
    let old = UPSTREAM_UNSTREAMED_RESPONSE_TIMEOUT;
    for format in FORMATS {
        let (provider, mut rx) = relay(format, Duration::from_secs(1), old * 2, false, 1).await;
        tokio::time::advance(old + Duration::from_secs(1)).await;
        whole_response_headers(&provider, "").await;
        assert!(matches!(rx.recv().await, Some(Ok(UpstreamEvent::Head(_)))));
        provider
            .writes
            .send(format!("{}0\r\n\r\n", chunk(&whole_response(format))))
            .await
            .unwrap();
        data(&mut rx, true).await;
        let Some(Ok(UpstreamEvent::Usage(usage))) = rx.recv().await else {
            panic!("completed response must retain billing usage");
        };
        assert_eq!(usage.total_tokens, 2);
        assert!(rx.recv().await.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn non_stream_headers_and_partial_body_cannot_extend_the_deadline() {
    let timeout = Duration::from_secs(4);
    for format in FORMATS {
        let (provider, mut rx) =
            relay(format, Duration::from_secs(1), timeout, false, u64::MAX).await;
        tokio::time::advance(timeout / 2).await;
        // Headers and the first body chunk arrive together, before the original deadline.
        whole_response_headers(&provider, "{").await;
        assert!(matches!(rx.recv().await, Some(Ok(UpstreamEvent::Head(_)))));
        tokio::time::advance(timeout / 4).await;
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        tokio::time::advance(timeout / 4 + Duration::from_millis(1)).await;
        let error = rx
            .recv()
            .await
            .unwrap()
            .err()
            .expect("incomplete response must time out");
        assert_eq!(error.code(), tonic::Code::DeadlineExceeded);
        assert!(dexdo_proto::is_retryable_upstream(&error));
        assert!(error.message().contains("timeout_ms=4000"));
        assert!(error.message().contains("timeout_kind=provider_response,"));
        assert!(error.message().contains("stage=provider_response_body"));
        assert!(rx.recv().await.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn non_stream_response_headers_use_the_configured_deadline() {
    let timeout = Duration::from_secs(4);
    for format in FORMATS {
        let (_provider, mut rx) =
            relay(format, Duration::from_secs(1), timeout, false, u64::MAX).await;
        tokio::time::advance(timeout / 2).await;
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        tokio::time::advance(timeout / 2 + Duration::from_millis(1)).await;
        let error = rx
            .recv()
            .await
            .unwrap()
            .err()
            .expect("missing response headers must time out");
        assert_eq!(error.code(), tonic::Code::DeadlineExceeded);
        assert!(error.message().contains("timeout_ms=4000"));
        assert!(error.message().contains("timeout_kind=provider_response,"));
        assert!(error.message().contains("stage=provider_response_headers"));
    }
}

#[tokio::test(start_paused = true)]
async fn health_probes_ignore_both_inference_timeout_settings() {
    for format in [ApiFormat::ChatCompletions, ApiFormat::Messages] {
        let mut provider = provider().await;
        let upstream = upstream(
            &provider,
            format,
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        let probe = tokio::spawn(async move { upstream.check_health().await });
        (&mut provider.connected).await.unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(!probe.is_finished());
        tokio::time::advance(SellerLivenessParams::canonical().health_cycle_timeout).await;
        let failure = probe.await.unwrap().unwrap_err().to_string();
        assert!(
            failure.contains("stage=provider_response_headers"),
            "{failure}"
        );
        assert!(
            failure.contains(&format!(
                "timeout_ms={}",
                SellerLivenessParams::canonical()
                    .health_cycle_timeout
                    .as_millis()
            )),
            "{failure}"
        );
    }
}
