#[tokio::test(start_paused = true)]
async fn issue_2294_review_probe_confirmation_budget_preserves_inconclusive_result() {
    let tc = Address::parse(&format!("0:{}", "a".repeat(64))).unwrap();
    let reads = AtomicUsize::new(0);
    let started = tokio::time::Instant::now();
    let read = || {
        let ordinal = reads.fetch_add(1, Ordering::Relaxed);
        std::future::ready(Ok(Some(DealChainState {
            probe_accepted: ordinal >= crate::params::TC_BOOL_CONFIRM_MAX_READS,
            ..pending()
        })))
    };
    let error = wait_tc_bool_with(&tc, "probeAccepted", true, read)
        .await
        .unwrap_err();
    assert!(matches!(error, ChainError::AmbiguousSubmit(_)), "{error}");
    assert_eq!(
        reads.load(Ordering::Relaxed),
        crate::params::TC_BOOL_CONFIRM_MAX_READS
    );
    assert_eq!(
        started.elapsed(),
        crate::params::TC_BOOL_CONFIRM_POLL_INTERVAL
            * crate::params::TC_BOOL_CONFIRM_MAX_READS as u32
    );
    wait_tc_bool_with(&tc, "probeAccepted", true, read)
        .await
        .unwrap();
    assert_eq!(
        reads.load(Ordering::Relaxed),
        crate::params::TC_BOOL_CONFIRM_MAX_READS + 1
    );
}

#[tokio::test(start_paused = true)]
async fn issue_2294_review_probe_confirmation_keeps_permanent_contract_errors() {
    let tc = Address::parse(&format!("0:{}", "a".repeat(64))).unwrap();
    let reads = AtomicUsize::new(0);
    let error = wait_tc_bool_with(&tc, "probeAccepted", true, || {
        reads.fetch_add(1, Ordering::Relaxed);
        std::future::ready(Err(ChainError::Contract("ERR_INVALID_SENDER".into())))
    })
    .await
    .unwrap_err();
    assert!(matches!(error, ChainError::Contract(_)));
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}
