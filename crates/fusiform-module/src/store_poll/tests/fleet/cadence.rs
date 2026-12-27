use super::{daemon::Daemon, module::Outage, *};

#[tokio::test]
async fn cadence_returns_to_ten_minutes_after_recovery() {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    let start = Instant::now();

    let interval = module.poller.poll_interval(true, &module.signals).await;
    let mut next = PollDeadline::after(start, 0, interval);
    for minute in 1..10 {
        assert!(!next.due(
            start + Duration::from_secs(60 * minute),
            60_000 * minute as i64
        ));
    }
    assert!(next.due(start + Duration::from_secs(600), 600_000));

    let online = module.go_offline();
    let succeeded = module.tick().await;
    assert!(!succeeded);
    let interval = module
        .poller
        .poll_interval(succeeded, &module.signals)
        .await;
    let mut retry = PollDeadline::after(start, 0, interval);
    assert!(!retry.due(start + Duration::from_millis(59_999), 59_999));
    assert!(retry.due(start + Duration::from_secs(60), 60_000));

    module.go_online(online);
    let succeeded = module.tick().await;
    assert!(succeeded);
    assert_eq!(
        module
            .poller
            .poll_interval(succeeded, &module.signals)
            .await,
        600_000
    );
}

#[tokio::test]
async fn cadence_waiting_for_proof_installation_or_history_is_fast() {
    let fixture = Fixture::new(KID, KID);
    fixture.list(1, false, None);
    let mut module = Module::start(fixture, folder());
    assert_eq!(
        module.poller.poll_interval(true, &module.signals).await,
        60_000
    );
    assert!(module.quick().await);
    assert!(module.poller.has_early_catalog());
    assert_eq!(
        module.poller.poll_interval(true, &module.signals).await,
        60_000
    );
    module.machine.set_free(0);
    assert!(!module.tick().await);
    assert_eq!(
        module.poller.poll_interval(true, &module.signals).await,
        60_000
    );
    module.machine.set_free(u64::MAX);
    assert!(module.tick().await);
    assert_eq!(
        module.poller.poll_interval(true, &module.signals).await,
        600_000
    );

    module.signals.set_history_loading(true);
    assert_eq!(
        module.poller.poll_interval(true, &module.signals).await,
        60_000
    );
    module.signals.set_history_loading(false);
    module.signals.set_restore_ack_pending(true);
    assert_eq!(
        module.poller.poll_interval(true, &module.signals).await,
        600_000
    );
}

#[tokio::test]
async fn cadence_pending_trust_or_vault_write_is_fast_even_on_a_successful_poll() {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    let state = module.dir.path().join(module::STATE);
    module
        .signals
        .catalog_trust
        .deny_write_for_tests(Some(state));
    module.fixture.list(2, false, None);
    assert!(
        module.tick().await,
        "the already-proven catalog still matches the head"
    );
    assert_eq!(
        module.poller.poll_interval(true, &module.signals).await,
        60_000
    );
    module.signals.catalog_trust.deny_write_for_tests(None);
    assert!(module.tick().await);
    assert_eq!(
        module.poller.poll_interval(true, &module.signals).await,
        600_000
    );

    module.vault.outage(Some(Outage::Unreachable));
    module.fixture.list(3, false, None);
    assert!(
        module.tick().await,
        "the vault write failed, not the head check"
    );
    assert_eq!(
        module.poller.poll_interval(true, &module.signals).await,
        60_000
    );
    module.vault.outage(None);
    assert!(module.tick().await);
    assert_eq!(
        module.poller.poll_interval(true, &module.signals).await,
        600_000
    );
}

#[tokio::test]
async fn cadence_cached_daemon_reads_only_need_an_online_poll_for_pending_work() {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    let daemon = Daemon::new();
    module.poller.use_daemon_lists(daemon.clone());
    let active = [model_key(KID, false, None), model_key(NEW, false, None)];
    daemon.offer(&module.fixture.sign_keys(2, &active));
    for _ in 0..2 {
        assert!(
            !module
                .poller
                .cached_keys_need_poll(&module.store, &module.signals)
                .await
        );
    }
    assert_eq!(daemon.take_calls(), [false, false]);
    assert_eq!(module.saved_seq(), 2);
    assert!(module.requested().is_empty());

    let withdrawn = [model_key(KID, true, None), model_key(NEW, false, None)];
    daemon.offer(&module.fixture.sign_keys(3, &withdrawn));
    assert!(
        module
            .poller
            .cached_keys_need_poll(&module.store, &module.signals)
            .await
    );
    module.assert(Withdrawn, false, Reads::Withdrawn).await;
    assert_eq!(
        module.poller.poll_interval(true, &module.signals).await,
        60_000
    );
    assert_eq!(daemon.take_calls(), [false]);
    assert!(module.requested().is_empty(), "the withdrawal is local");
}

#[tokio::test]
async fn cadence_a_contradictory_key_list_needs_an_online_poll() {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    let daemon = Daemon::new();
    module.poller.use_daemon_lists(daemon.clone());
    let rival = [model_key(KID, false, None), model_key(NEW, true, None)];
    daemon.offer(&module.fixture.sign_keys(1, &rival));
    assert!(
        module
            .poller
            .cached_keys_need_poll(&module.store, &module.signals)
            .await
    );
    module.assert_served(2).await;
    assert!(module.requested().is_empty());
}
