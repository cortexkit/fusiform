//! The daemon is a second source of the key list. It has to be able to stop the
//! catalog while the model store does not answer, and nothing it says is trusted
//! without the root's signature.

use std::time::Duration;

use super::{
    super::super::{EarlyList, KeyListError, KeyListReply, KeyListRoute, Refresh},
    trust::{Module, Reads},
    *,
};

pub(super) struct Daemon {
    /// What a plain request returns: the signed text, no list, or an error code.
    local: Mutex<Result<Option<Vec<u8>>, &'static str>>,
    /// What a request with `refresh` returns.
    refreshed: Mutex<(Option<Vec<u8>>, Refresh)>,
    calls: Mutex<Vec<bool>>,
    called: tokio::sync::Notify,
}

impl Daemon {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            local: Mutex::new(Ok(None)),
            refreshed: Mutex::new((None, Refresh::Failed)),
            calls: Mutex::default(),
            called: tokio::sync::Notify::new(),
        })
    }

    pub(super) fn offer(&self, list: &[u8]) {
        *self.local.lock().unwrap() = Ok(Some(list.to_vec()));
    }

    fn take_calls(&self) -> Vec<bool> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl KeyListRoute for Daemon {
    async fn get(&self, refresh: bool) -> Result<KeyListReply, KeyListError> {
        self.calls.lock().unwrap().push(refresh);
        self.called.notify_one();
        let text = |list: Option<Vec<u8>>| list.map(|list| String::from_utf8(list).unwrap());
        if refresh {
            let (list, outcome) = self.refreshed.lock().unwrap().clone();
            return Ok(KeyListReply {
                envelope: text(list),
                refresh: Some(outcome),
            });
        }
        match self.local.lock().unwrap().clone() {
            Ok(list) => Ok(KeyListReply {
                envelope: text(list),
                refresh: None,
            }),
            Err(code) => Err(KeyListError(code.into())),
        }
    }
}

/// A module that applied release 2 under list 1, and the daemon beside it.
async fn module() -> (Module, Arc<Daemon>) {
    let mut module = Module::new(Fixture::new(KID, KID)).await;
    let daemon = Daemon::new();
    module.poller.use_daemon_lists(daemon.clone());
    (module, daemon)
}

fn keys(closed: bool) -> [Value; 2] {
    [model_key(KID, closed, None), model_key(NEW, false, None)]
}

fn problem(module: &Module) -> String {
    let health = crate::health::report(&module.signals, crate::route::now_ms());
    assert_eq!(health.status, HealthStatus::Degraded);
    health.detail.unwrap()
}

#[tokio::test]
async fn fleet_daemon_withdrawal_stops_reads_without_the_model_store() {
    // The store is unreachable, refuses, or still serves the old list.
    for store_status in [None, Some(503), Some(200)] {
        for restarted in [false, true] {
            let (mut module, daemon) = module().await;
            match store_status {
                None => module.fixture.replies.lock().unwrap().clear(),
                Some(200) => (),
                Some(status) => {
                    let mut replies = module.fixture.replies.lock().unwrap();
                    for reply in replies.values_mut() {
                        reply.status = status;
                    }
                }
            }
            if restarted {
                module = module.restart(|_| {});
                module.poller.use_daemon_lists(daemon.clone());
            }
            daemon.offer(&module.fixture.sign_keys(2, &keys(true)));
            assert!(!module.tick().await);
            let trust = module
                .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
                .await;
            assert_eq!(trust.key_list_seq, 2);
            assert_eq!(trust::saved_seq(&module.store), 2);
            assert_eq!(daemon.take_calls(), [false]);
        }
    }
}

#[tokio::test]
async fn fleet_daemon_list_is_judged_before_the_trust_file_is_written_at_start() {
    let Module {
        fixture,
        dir,
        store,
        poller,
        signals,
    } = Module::new(Fixture::new(KID, KID)).await;
    drop((poller, signals));
    // Without the file, only the lists can tell that nothing may be served.
    for name in ["catalog-trust.json", "catalog-trust-record.json"] {
        std::fs::remove_file(store.path().with_file_name(name)).unwrap();
    }
    let daemon = Daemon::new();
    daemon.offer(&fixture.sign_keys(2, &keys(true)));

    let mut poller = fixture.poller(&store);
    poller.use_daemon_lists(daemon.clone());
    let early = EarlyList::request(daemon.clone());
    daemon.called.notified().await;
    tokio::task::yield_now().await;
    poller.take_early_list(early).await;
    let (poller, signals) = fixture.start_poller(&store, poller);
    let module = Module {
        fixture,
        dir,
        store,
        poller,
        signals,
    };
    let trust = module
        .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
        .await;
    assert_eq!(trust.key_list_seq, 2);
    assert!(trust.since_ms > 0);
}

#[tokio::test]
async fn fleet_daemon_that_never_answers_does_not_hold_up_a_start() {
    struct Silent;
    #[async_trait::async_trait]
    impl KeyListRoute for Silent {
        async fn get(&self, _: bool) -> Result<KeyListReply, KeyListError> {
            std::future::pending().await
        }
    }
    let (mut module, _) = module().await;
    module.poller.use_daemon_lists(Arc::new(Silent));
    let early = EarlyList::request(Arc::new(Silent));
    tokio::time::timeout(Duration::from_secs(1), module.poller.take_early_list(early))
        .await
        .expect("a start never waits");
}

#[tokio::test]
async fn fleet_daemon_with_an_older_list_changes_nothing() {
    let (mut module, daemon) = module().await;
    let older = module.fixture.sign_keys(1, &keys(true));
    module.fixture.list(2, false, None);
    daemon.offer(&module.fixture.list(2, false, None));
    assert!(module.tick().await);
    assert_eq!(trust::saved_seq(&module.store), 2);

    daemon.offer(&older);
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    assert!(module.tick().await);
    let trust = module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
    assert_eq!(trust.key_list_seq, 2);
    assert_eq!(module.signals.store_applied_release(), Some(3));
}

#[tokio::test]
async fn fleet_daemon_list_without_the_roots_signature_is_ignored() {
    let (mut module, daemon) = module().await;
    let genuine = module.fixture.sign_keys(2, &keys(true));
    let mut altered: Value = serde_json::from_slice(&genuine).unwrap();
    let document = altered["document"].as_str().unwrap();
    altered["document"] = json!(document.replace("\"seq\":2", "\"seq\":3"));
    module.fixture.root.1 = 99;
    let other_root = module.fixture.sign_keys(2, &keys(true));
    module.fixture.root.1 = 25;
    for forged in [
        altered.to_string().into_bytes(),
        other_root,
        b"not a list".to_vec(),
    ] {
        daemon.offer(&forged);
        assert!(module.tick().await);
        let trust = module
            .assert(CatalogTrustState::Verified, false, Reads::Served)
            .await;
        assert_eq!(trust.key_list_seq, 1);
    }
    // The store's list still counts, and so does its withdrawal.
    module.fixture.serve_keys(2, &keys(true));
    assert!(!module.tick().await);
    module
        .assert(CatalogTrustState::Withdrawn, false, Reads::Withdrawn)
        .await;
}

#[tokio::test]
async fn fleet_daemon_errors_leave_the_store_as_the_only_source() {
    let (mut module, daemon) = module().await;
    for code in [
        "not_available",
        "busy",
        "local_state_damaged",
        "not_registered",
    ] {
        *daemon.local.lock().unwrap() = Err(code);
        module.fixture.next(KID, None);
        module.fixture.head(2, KID);
        assert!(module.tick().await, "{code}");
        module
            .assert(CatalogTrustState::Verified, false, Reads::Served)
            .await;
    }
    assert_eq!(module.signals.store_applied_release(), Some(6));
}

#[tokio::test]
async fn fleet_daemon_and_store_that_contradict_each_other_defer_new_releases() {
    // Two lists with one sequence, whichever of the two is known first.
    for daemon_first in [false, true] {
        let (mut module, daemon) = module().await;
        let kept = module.fixture.sign_keys(2, &keys(false));
        let other = module.fixture.sign_keys(2, &keys(true));
        if daemon_first {
            daemon.offer(&kept);
            serve_list(&module.fixture.replies, &other);
        } else {
            serve_list(&module.fixture.replies, &kept);
            assert!(module.tick().await);
            daemon.offer(&other);
        }
        module.fixture.next(NEW, None);
        module.fixture.head(2, NEW);
        for _ in 0..2 {
            assert!(!module.tick().await);
            let trust = module
                .assert(CatalogTrustState::Verified, false, Reads::Served)
                .await;
            assert_eq!(trust.key_list_seq, 2);
            assert_eq!(module.signals.store_applied_release(), Some(2));
            let problem = problem(&module);
            assert!(problem.contains("conflicting"), "{problem}");
        }
        let saved = std::fs::read(trust::saved_list(&module.store)).unwrap();
        let saved: Value = serde_json::from_slice(&saved).unwrap();
        let text = |list: &[u8]| String::from_utf8(list.to_vec()).unwrap();
        assert_eq!(saved["list"], text(&kept));
        assert_eq!(saved["rival"], text(&other));
    }
}

#[tokio::test]
async fn fleet_daemon_list_is_used_while_the_store_serves_an_older_one() {
    let (mut module, daemon) = module().await;
    let newer = [
        model_key(KID, false, None),
        model_key(NEW, false, None),
        model_key(LATER_CUTOFF_KEY, false, None),
    ];
    daemon.offer(&module.fixture.sign_keys(2, &newer));
    module.fixture.next(LATER_CUTOFF_KEY, None);
    module.fixture.head(2, LATER_CUTOFF_KEY);
    assert!(module.tick().await);
    assert_eq!(module.signals.store_applied_release(), Some(3));
    assert_eq!(trust::saved_seq(&module.store), 2);
    // The list was enough, so there was no reason for a refresh.
    assert_eq!(daemon.take_calls(), [false]);

    // Without the daemon, the older list says nothing new can be trusted.
    *daemon.local.lock().unwrap() = Err("busy");
    module.fixture.next(KID, None);
    module.fixture.head(2, KID);
    assert!(!module.tick().await);
    assert_eq!(module.signals.store_applied_release(), Some(3));
    module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;
}

#[tokio::test]
async fn fleet_daemon_refreshes_only_for_a_signer_no_list_names() {
    let (mut module, daemon) = module().await;
    let newer = [
        model_key(KID, false, None),
        model_key(NEW, false, None),
        model_key(LATER_CUTOFF_KEY, false, None),
    ];
    let newer = module.fixture.sign_keys(2, &newer);
    module.fixture.next(LATER_CUTOFF_KEY, None);
    module.fixture.head(2, LATER_CUTOFF_KEY);

    // After a failed refresh nothing is taken on, whatever the reply contains.
    *daemon.refreshed.lock().unwrap() = (Some(newer.clone()), Refresh::Failed);
    assert!(!module.tick().await);
    assert_eq!(daemon.take_calls(), [false, true]);
    assert_eq!(module.signals.store_applied_release(), Some(2));
    assert_eq!(trust::saved_seq(&module.store), 1);
    module
        .assert(CatalogTrustState::Verified, false, Reads::Served)
        .await;

    *daemon.refreshed.lock().unwrap() = (Some(newer), Refresh::Advanced);
    assert!(module.tick().await);
    assert_eq!(daemon.take_calls(), [false, true]);
    assert_eq!(module.signals.store_applied_release(), Some(3));
    assert_eq!(trust::saved_seq(&module.store), 2);

    // A release that is refused for another reason asks for nothing.
    let mut closed = model_key(NEW, true, None);
    closed["state"] = json!("compromised");
    let keys = [
        model_key(KID, false, None),
        closed,
        model_key(LATER_CUTOFF_KEY, false, None),
    ];
    module.fixture.serve_keys(3, &keys);
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    assert!(!module.tick().await);
    assert_eq!(daemon.take_calls(), [false]);
}

#[tokio::test]
async fn fleet_daemon_is_asked_at_once_after_a_reconnect() {
    let (module, daemon) = module().await;
    let list = module.fixture.sign_keys(2, &keys(true));
    let (store, signals) = (module.store.clone(), module.signals.clone());
    let running = tokio::spawn(module.poller.run(store.clone(), signals.clone(), || ()));
    let asked = || tokio::time::timeout(Duration::from_secs(20), daemon.called.notified());
    asked().await.expect("the first poll");
    daemon.offer(&list);
    // The next ordinary poll is a minute away.
    signals.record_daemon_reconnect();
    asked().await.expect("a poll after the reconnect");
    tokio::time::timeout(Duration::from_secs(20), async {
        while trust::on_disk(&store).state != CatalogTrustState::Withdrawn {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the withdrawal arrives with it");
    running.abort();
}

#[tokio::test]
async fn pinned_key_poller_never_asks_the_daemon() {
    let fixture = Fixture::new(KID, KID);
    let dir = tempfile::tempdir().unwrap();
    let store = fixture.store(&dir);
    let keys = ReleaseKeys::from([(KID.into(), signer(KID).verifying_key())]);
    let mut pinned = StorePoller::new(fixture.url.clone(), keys).unwrap();
    let daemon = Daemon::new();
    pinned.use_daemon_lists(daemon.clone());
    assert_eq!(pinned.poll(&store).await.unwrap(), 2);
    assert!(daemon.take_calls().is_empty());
}
