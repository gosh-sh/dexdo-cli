use super::*;
use crate::buyer::verify::Verdict;
use axum::{http::StatusCode, response::IntoResponse, routing::post, Json, Router};
use dexdo_core::params::{
    DEFAULT_SPOTCHECK_PROBE, REFERENCE_SAMPLE_SEED, SPOTCHECK_REFERENCE_MAX_ATTEMPTS,
};
use std::sync::atomic::AtomicUsize;

/// None is an unavailable reference; false/true are different/matching answer variants.
async fn observe_references(replies: Vec<Option<bool>>) -> (Verdict, usize) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move |Json(body): Json<serde_json::Value>| {
            let index = seen.fetch_add(1, Ordering::SeqCst);
            let reply = replies.get(index).copied().flatten();
            async move {
                assert_eq!(body["messages"][0]["content"], DEFAULT_SPOTCHECK_PROBE);
                assert_eq!(body["temperature"], 0.0);
                assert_eq!(body["seed"], REFERENCE_SAMPLE_SEED);
                assert_eq!(body["max_tokens"], CONTENT_PROBE_MAX_TOKENS);
                match reply {
                    None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    Some(matches) => Json(serde_json::json!({"choices": [{"message": {
                        "content": if matches {
                            format!("mock-reply: {DEFAULT_SPOTCHECK_PROBE}")
                        } else {
                            "17 times 23 equals 391".to_string()
                        }
                    }}]}))
                    .into_response(),
                }
            }
        }),
    );
    let reference = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    // Each listener owns its key variable, so parallel cases cannot remove one another's key.
    let key_env = format!("DEXDO_FIXTURE_B7_2183_{}", addr.port());
    std::env::set_var(&key_env, "test-key");
    let models = probe_models("identity probe", &format!("http://{addr}"), &key_env);
    let harness = weekly_route_harness_gated(
        PROBE_CLAIM,
        false,
        SUB_WEEK_LEN.as_secs(),
        UNCONSTRAINED_UPSTREAM,
        ContentGate::skip(),
        crate::seller::UpstreamConfig::Mock,
    )
    .await;
    let deal = harness.deals.current().await.unwrap();
    let seller_billed_before = harness.seller.billed_tokens(&deal.route.token_contract);
    let probe_tokens =
        CONTENT_PROBE_MAX_TOKENS + DEFAULT_SPOTCHECK_PROBE.split_whitespace().count() as u64;
    let verdict = harness
        .buyer
        .reference_spotcheck(
            &deal.route.handover,
            &deal.route.token_contract,
            "dexdo-mock",
            "dexdo-mock",
            CONTENT_PROBE_MAX_TOKENS,
            probe_tokens,
            &models,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        harness.seller.calls(),
        2,
        "one authorization and one paid OpenStream, regardless of reference retries"
    );
    assert_eq!(
        harness.seller.billed_tokens(&deal.route.token_contract),
        seller_billed_before + probe_tokens
    );
    let result = (verdict, calls.load(Ordering::SeqCst));
    harness.shutdown().await;
    reference.abort();
    let _ = reference.await;
    std::env::remove_var(key_env);
    result
}

#[tokio::test]
async fn issue_2183_later_reference_variant_passes_without_rebuying_seller_probe() {
    let mut replies = vec![Some(false); SPOTCHECK_REFERENCE_MAX_ATTEMPTS];
    *replies.last_mut().unwrap() = Some(true);
    let (verdict, references) = observe_references(replies).await;
    assert_eq!(verdict, Verdict::Pass);
    assert_eq!(references, SPOTCHECK_REFERENCE_MAX_ATTEMPTS);
}

#[tokio::test]
async fn issue_2183_substituting_seller_bails_after_all_reference_attempts() {
    let (verdict, references) =
        observe_references(vec![Some(false); SPOTCHECK_REFERENCE_MAX_ATTEMPTS]).await;
    assert!(matches!(verdict, Verdict::Bail(_)), "{verdict:?}");
    assert_eq!(references, SPOTCHECK_REFERENCE_MAX_ATTEMPTS);
}

#[tokio::test]
async fn issue_2183_reference_errors_do_not_hide_successful_comparisons() {
    let limit = SPOTCHECK_REFERENCE_MAX_ATTEMPTS;
    for (sample, expected_pass) in [(None, true), (Some(false), false), (Some(true), true)] {
        let mut replies = vec![None; limit];
        replies[limit / 2] = sample;
        let (verdict, references) = observe_references(replies).await;
        assert_eq!(
            verdict == Verdict::Pass,
            expected_pass,
            "{sample:?}: {verdict:?}"
        );
        assert_eq!(
            references,
            if sample == Some(true) {
                limit / 2 + 1
            } else {
                limit
            }
        );
    }
}

proptest::proptest! {
    #[test]
    fn issue_2183_one_paid_probe_and_bounded_references(
        replies in proptest::collection::vec(
            proptest::option::of(proptest::bool::ANY),
            SPOTCHECK_REFERENCE_MAX_ATTEMPTS,
        ),
    ) {
        let matched = replies.iter().position(|reply| *reply == Some(true));
        let expected_pass = matched.is_some() || replies.iter().all(Option::is_none);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (verdict, references) = runtime.block_on(observe_references(replies));
        proptest::prop_assert_eq!(verdict == Verdict::Pass, expected_pass, "{:?}", verdict);
        proptest::prop_assert_eq!(references, matched.map_or(SPOTCHECK_REFERENCE_MAX_ATTEMPTS, |i| i + 1));
    }
}
