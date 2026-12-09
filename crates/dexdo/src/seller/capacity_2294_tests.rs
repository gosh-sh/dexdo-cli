// Atomic allocation recovery must not turn a temporary storage outage into terminal capacity.
#[test]
fn issue_2294_storage_recovery_keeps_one_charge_before_and_after_rename() {
    for after_rename in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let tc = "0:storage-recovery-2294".to_string();
        let manager = CapacityManager::in_deals_dir(directory.path().into());
        manager
            .reconcile_deal(&tc, state(true, TICK_SIZE), ordinary(ORDINARY_FUNDED))
            .unwrap();
        let first = manager
            .admit_shared(
                &tc,
                100,
                dexdo_core::params::SELLER_MAX_CONCURRENT_REQUESTS_PER_DEAL,
            )
            .unwrap();
        let second = manager
            .admit_shared(
                &tc,
                100,
                dexdo_core::params::SELLER_MAX_CONCURRENT_REQUESTS_PER_DEAL,
            )
            .unwrap();
        inject_storage_failure(directory.path(), &tc, after_rename);
        assert!(super::super::storage_unavailable(
            &first.finish_response(30, false).unwrap_err()
        ));
        assert!(matches!(
            manager.admit_shared(
                &tc,
                1,
                dexdo_core::params::SELLER_MAX_CONCURRENT_REQUESTS_PER_DEAL
            ),
            Err(ReserveError::OnchainLimit)
        ));
        assert!(super::super::storage_unavailable(
            &second.finish_response(20, false).unwrap_err()
        ));
        assert!(super::super::storage_unavailable(
            &manager
                .reconcile_deal(&tc, state(true, TICK_SIZE), ordinary(ORDINARY_FUNDED))
                .unwrap_err()
        ));
        assert_eq!(
            first.finish_response(30, false).unwrap(),
            (30, Some(TICK_SIZE as u64 + 30))
        );
        assert_eq!(
            second.finish_response(20, false).unwrap(),
            (20, Some(TICK_SIZE as u64 + 50))
        );
        assert!(
            first.finish_response(30, false).is_err(),
            "the recovered allocation remains single use"
        );
        let snapshot = manager.snapshot(&tc).unwrap().unwrap();
        assert_eq!(snapshot.local_delivered_after_anchor, 50);
        assert_eq!(manager.active_shared_requests(&tc), 0);
        let restarted = CapacityManager::in_deals_dir(directory.path().into());
        assert_eq!(
            restarted
                .reconcile_deal(&tc, state(true, TICK_SIZE), ordinary(ORDINARY_FUNDED))
                .unwrap(),
            Some(snapshot)
        );
        assert_invariant(snapshot);
    }
}

#[test]
fn issue_2294_storage_recovery_rejects_a_foreign_record_without_overwriting_it() {
    let directory = tempfile::tempdir().unwrap();
    let tc = "0:storage-conflict-2294".to_string();
    let manager = CapacityManager::in_deals_dir(directory.path().into());
    manager
        .reconcile_deal(&tc, state(true, TICK_SIZE), ordinary(ORDINARY_FUNDED))
        .unwrap();
    let request = manager
        .admit_shared(
            &tc,
            100,
            dexdo_core::params::SELLER_MAX_CONCURRENT_REQUESTS_PER_DEAL,
        )
        .unwrap();
    inject_storage_failure(directory.path(), &tc, true);
    assert!(request.finish_response(30, false).is_err());
    let path = capacity_path(&directory.path().join("seller-capacity"), &tc);
    let mut foreign = load_record(&path).unwrap().unwrap();
    foreign.token_contract = "0:foreign-2294".into();
    let bytes = serde_json::to_vec(&foreign).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let error = request.finish_response(30, false).unwrap_err();
    assert!(error.to_string().contains("conflicting accounting"));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(matches!(
        manager.admit_shared(
            &tc,
            1,
            dexdo_core::params::SELLER_MAX_CONCURRENT_REQUESTS_PER_DEAL
        ),
        Err(ReserveError::Terminal)
    ));
}
