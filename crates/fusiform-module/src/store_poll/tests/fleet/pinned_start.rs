use super::{
    daemon::Daemon,
    module::{execute, folder, Outage, STATE, STORE, TRUST},
    *,
};
use crate::files::faults::{Fault, Watch};

const PINNED: &str = "catalog-trust-record.json";
const BASE: &str = "/v1/history/base.json";
const RELEASE: &str = "/v1/releases/2";

async fn pinned(signer_id: &'static str, history: bool) -> (Module, CatalogTrust) {
    let mut fixture = Fixture::new(signer_id, signer_id).with_base_plan_price();
    if !history {
        // A snapshot synthesizes a grade reason. Give the fixture's base that
        // same reason so loading history adds dates, not a different answer.
        let mut history = fixture
            .snapshot
            .history_attestation
            .as_ref()
            .unwrap()
            .body
            .clone();
        let mut base: Value =
            serde_json::from_slice(&fixture.replies.lock().unwrap()[BASE].body).unwrap();
        base["tables"]["quality_grade_era"][0]["reason"] = json!("published curation version 1");
        let base = serde_json::to_vec(&base).unwrap();
        history.history[0].sha256 = sha256(&base);
        fixture.object(BASE, base);
        fixture.attest(history, signer_id);
    }
    fixture.pinned_start_key = Some(KID);
    let directory = folder();
    let store = fixture.store(&directory);
    let keys = ReleaseKeys::from([
        (KID.into(), signer(KID).verifying_key()),
        (signer_id.into(), signer(signer_id).verifying_key()),
    ]);
    let mut poller = StorePoller::new(fixture.url.clone(), keys).unwrap();
    let signals = start_signals(&fixture.url, &store, &mut poller);
    if history {
        assert!(poller.poll_tick(&store, &signals).await);
    } else {
        assert!(poller.serve_current_first(&store, &signals).await);
    }
    drop((poller, signals));
    // The pinned quick start counts models in a background reader.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while Arc::strong_count(&store) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(store);
    let trust = fusiform_protocol::read_catalog_trust(&directory.path().join(TRUST)).unwrap();
    assert_eq!((trust.state, trust.key_list_seq), (Verified, 0));
    fixture.list(1, false, None);
    (Module::start(fixture, directory), trust)
}

async fn assert_kept(module: &Module, trust: &CatalogTrust) {
    assert_eq!(&module.assert(Verified, true, Reads::Served).await, trust);
    assert!(module.vault.bytes().is_none());
}

#[tokio::test]
async fn pinned_start_serves_old_answers_while_the_proof_is_built() {
    let (mut module, trust) = pinned(KID, true).await;
    let base = module.take(BASE);
    assert!(module.quick().await, "the pinned catalog waited for replay");
    assert_kept(&module, &trust).await;
    for body in [
        br#"{"name":"catalog.get","arguments":{"at_ms":1795046400000}}"#.as_slice(),
        br#"{"name":"catalog.history","arguments":{"provider_id":"zeta","model_id":"mini","fact_key":"model.name"}}"#,
    ] {
        let answer = request(&module.store, &module.signals, body).await;
        assert!(matches!(answer, HandlerOutcome::Response(_)), "{answer:?}");
    }
    assert!(!module.tick().await);
    assert_kept(&module, &trust).await;
    module = module.restart(|path| assert!(path.join(STATE).exists()));
    assert!(module.quick().await);
    assert_kept(&module, &trust).await;
    module.fixture.object(BASE, base);
    module.machine.pass(1);
    let signals = Arc::clone(&module.signals);
    let result = module
        .poller
        .poll_with_progress(&module.store, move |_| {
            assert!(
                signals.catalog_read_refusal().is_none(),
                "reads closed during proof"
            );
        })
        .await;
    assert_eq!(result.unwrap(), 2);
    let after = module.assert(Verified, false, Reads::Served).await;
    assert_eq!(after.id, trust.id);
    assert_eq!(after.key_list_seq, 1);
    assert_eq!(module.vault.record()["trust_id"], trust.id);
    assert!(module.events().is_empty());
}

#[tokio::test]
async fn pinned_start_keeps_the_id_when_more_history_becomes_available() {
    let (mut module, trust) = pinned(KID, false).await;
    assert!(!module.store.has_complete_history().unwrap());
    assert!(module.quick().await);
    assert_kept(&module, &trust).await;
    assert!(module.tick().await, "{}", module.issue());
    assert!(module.store.has_complete_history().unwrap());
    assert_eq!(module.public().id, trust.id);
}

#[tokio::test]
async fn pinned_start_compares_the_current_answers_of_a_snapshot_only_store() {
    let (module, trust) = pinned(KID, false).await;
    let mut module = module.restart(|path| {
        execute(
            &path.join(STORE),
            "UPDATE quality_grade_era SET reason = 'another reason'",
        )
    });
    assert!(module.quick().await);
    assert_kept(&module, &trust).await;
    assert!(module.tick().await, "{}", module.issue());
    assert_ne!(module.public().id, trust.id);
}

#[tokio::test]
async fn pinned_start_corrects_one_earlier_price_under_a_new_id() {
    let (module, trust) = pinned(KID, true).await;
    let mut module = module.restart(|path| {
        execute(
            &path.join(STORE),
            "UPDATE plan_price_era SET minor_units = 1",
        )
    });
    assert!(module.quick().await);
    assert_kept(&module, &trust).await;
    assert!(module.tick().await, "{}", module.issue());
    let now = module.assert(Verified, false, Reads::Served).await;
    assert_ne!(now.id, trust.id);
    assert_eq!(module.events(), [Verified]);
    assert_eq!(module.vault.record()["trust_id"], now.id);
}

#[tokio::test]
async fn pinned_start_refuses_a_bad_state_hash_or_a_silent_vault() {
    let (module, _) = pinned(KID, true).await;
    let mut module = module.restart(|path| {
        execute(
            &path.join(STORE),
            "UPDATE store_release SET state_hash = printf('%064d',0) WHERE release = 2",
        )
    });
    assert!(!module.quick().await);
    module.assert_reads(Reads::Unavailable).await;

    let (mut module, _) = pinned(KID, true).await;
    module.vault.outage(Some(Outage::Unreachable));
    assert!(!module.quick().await);
    module.assert_reads(Reads::Unavailable).await;
}

fn offline(module: &mut Module) -> Url {
    let online = module.fixture.url.clone();
    module.fixture.bundled = Some(module.fixture.list(1, false, None));
    module.fixture.url = Url::parse("http://127.0.0.1:0/").unwrap();
    (module.poller, module.signals) = module.fixture.start(&module.store);
    module.fixture.url = online.clone();
    online
}

/// A network that drops packets, like a stuck VPN: connections open, nothing comes.
#[tokio::test]
async fn pinned_start_serves_soon_when_the_network_hangs() {
    let (mut module, trust) = pinned(KID, true).await;
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let online = offline(&mut module);
    module.fixture.url = Url::parse(&format!("http://{}/", silent.local_addr().unwrap())).unwrap();
    (module.poller, module.signals) = module.fixture.start(&module.store);

    let started = std::time::Instant::now();
    assert!(module.quick().await);
    let waited = started.elapsed();
    assert!(waited < std::time::Duration::from_secs(20), "{waited:?}");
    assert_kept(&module, &trust).await;

    module.fixture.url = online;
    module = module.restart(|_| ());
    assert!(module.tick().await);
    assert_eq!(module.public().id, trust.id);
}

/// Sign the release document again, after a change to it.
fn sign_release(module: &Module, kid: &str, change: impl FnOnce(&mut Release)) {
    let body = module.fixture.replies.lock().unwrap()[RELEASE].body.clone();
    let mut release: Release = serde_json::from_slice(&body).unwrap();
    change(&mut release);
    release.signatures = sign_envelope(&release.envelope, kid, &signer(kid)).unwrap();
    let body = serde_json::to_vec(&release).unwrap();
    module.fixture.object(RELEASE, body);
}

#[tokio::test]
async fn pinned_start_checks_the_document_at_the_first_answer_after_an_outage() {
    for contradicts in [false, true] {
        let (mut module, trust) = pinned(KID, true).await;
        let online = offline(&mut module);
        assert!(module.quick().await);
        assert_kept(&module, &trust).await;

        if contradicts {
            sign_release(&module, KID, |release| {
                release.envelope.state_hash = release.envelope.curation_hash;
            });
        }
        module.poller.url = online;
        if contradicts {
            assert!(!module.quick().await);
            module.assert(Withdrawn, true, Reads::Withdrawn).await;
        } else {
            assert!(module.quick().await);
            assert_kept(&module, &trust).await;
            module = module.restart(|_| ());
            assert!(module.tick().await);
            assert_eq!(module.public().id, trust.id);
        }
    }
}

#[tokio::test]
async fn pinned_start_ignores_a_document_with_a_bad_signature() {
    for started_offline in [false, true] {
        let (mut module, trust) = pinned(KID, true).await;
        // The same number with another state hash, which would contradict the
        // stored catalog if the fixed key had signed it.
        sign_release(&module, NEW, |release| {
            release.envelope.state_hash = release.envelope.curation_hash;
        });
        if started_offline {
            let online = offline(&mut module);
            assert!(module.quick().await);
            module.poller.url = online;
        }
        assert!(module.quick().await, "offline start: {started_offline}");
        assert_kept(&module, &trust).await;
        if started_offline {
            // `offline` leaves this poller without a way to the key list.
            module = module.restart(|_| ());
        }
        // The signed history proves the stored release without that document.
        let result = module
            .poller
            .poll_with_progress(&module.store, |_| {})
            .await;
        assert_eq!(result.unwrap(), 2);
        assert_eq!(module.public().id, trust.id);
    }
}

#[derive(Clone, Copy, Debug)]
enum Unusable {
    Unavailable,
    Html,
    CutOff,
}

impl Unusable {
    fn response(self, good: &Response) -> Response {
        match self {
            Self::Unavailable => Response {
                status: 503,
                headers: String::new(),
                body: b"upstream unavailable".to_vec(),
            },
            Self::Html => {
                let body = b"<html>Sign in to use the network</html>".to_vec();
                Response {
                    status: 200,
                    headers: format!("ETag: \"{}\"\r\n", sha256(&body)),
                    body,
                }
            }
            Self::CutOff => Response {
                status: 200,
                headers: format!("{}Content-Length: {}\r\n", good.headers, good.body.len()),
                body: good.body[..good.body.len() / 2].to_vec(),
            },
        }
    }
}

async fn keeps_serving_without_an_answer(path: &str, reply: Unusable, started_offline: bool) {
    let (mut module, trust) = pinned(KID, true).await;
    let base = module.take(BASE);
    let set = |module: &Module, path: &str, response: Response| {
        module
            .fixture
            .replies
            .lock()
            .unwrap()
            .insert(path.into(), response);
    };
    let (release, list) = {
        let replies = module.fixture.replies.lock().unwrap();
        (replies[RELEASE].clone(), replies[LIST].clone())
    };
    module.fixture.bundled = Some(list.body.clone());
    module = module.restart(|_| ());

    if started_offline {
        for path in [RELEASE, LIST] {
            set(
                &module,
                path,
                Response {
                    status: 0,
                    headers: String::new(),
                    body: Vec::new(),
                },
            );
        }
        assert!(module.quick().await, "readiness without any HTTP reply");
        assert_kept(&module, &trust).await;
        set(&module, RELEASE, release.clone());
        set(&module, LIST, list.clone());
    }
    let good = if path == RELEASE { release } else { list };
    set(&module, path, reply.response(&good));
    module.requested();
    assert!(
        module.quick().await,
        "{path} {reply:?}, offline start: {started_offline}"
    );
    assert!(module.requested().iter().any(|request| request == path));
    assert_kept(&module, &trust).await;
    assert!(!module.tick().await, "proof finished without its history");
    assert!(module.requested().iter().any(|request| request == path));
    assert_kept(&module, &trust).await;

    set(&module, path, good);
    module.fixture.object(BASE, base);
    module.machine.pass(1);
    let signals = Arc::clone(&module.signals);
    let result = module
        .poller
        .poll_with_progress(&module.store, move |_| {
            assert!(
                signals.catalog_read_refusal().is_none(),
                "reads closed during recovery"
            );
        })
        .await;
    assert_eq!(result.unwrap(), 2);
    let after = module.assert(Verified, false, Reads::Served).await;
    assert_eq!(after.id, trust.id);
    assert_eq!(after.key_list_seq, 1);
    assert!(module.events().is_empty());
}

#[tokio::test]
async fn pinned_start_keeps_serving_through_unusable_release_replies() {
    for reply in [Unusable::Unavailable, Unusable::Html, Unusable::CutOff] {
        for started_offline in [false, true] {
            keeps_serving_without_an_answer(RELEASE, reply, started_offline).await;
        }
    }
}

#[tokio::test]
async fn pinned_start_keeps_serving_through_unusable_list_replies() {
    for reply in [Unusable::Unavailable, Unusable::Html, Unusable::CutOff] {
        for started_offline in [false, true] {
            keeps_serving_without_an_answer(LIST, reply, started_offline).await;
        }
    }
}

#[tokio::test]
async fn pinned_start_treats_a_newer_head_as_no_answer_about_the_stored_release() {
    let (mut module, trust) = pinned(KID, true).await;
    module.take(RELEASE);
    module.fixture.next(KID, None);
    module.fixture.head(2, KID);
    assert!(module.quick().await);
    assert!(module.requested().iter().any(|path| path == "/v1/head"));
    assert_kept(&module, &trust).await;
    assert!(module.tick().await, "{}", module.issue());
    assert_eq!(
        module.assert(Verified, false, Reads::Served).await.id,
        trust.id
    );
    assert_eq!(module.cursor(), 3);
}

#[tokio::test]
async fn pinned_start_rejects_a_signed_release_for_a_different_state() {
    for started_offline in [false, true] {
        let (mut module, trust) = pinned(KID, true).await;
        if started_offline {
            let online = offline(&mut module);
            assert!(module.quick().await);
            assert_kept(&module, &trust).await;
            module.poller.url = online;
        }
        let mut release: Release = serde_json::from_slice(&module.take(RELEASE)).unwrap();
        release.envelope.state_hash = sha256(b"a different catalog state");
        release.signatures = sign_envelope(&release.envelope, KID, &signer(KID)).unwrap();
        module
            .fixture
            .object(RELEASE, serde_json::to_vec(&release).unwrap());
        assert!(!module.quick().await);
        if started_offline {
            let withdrawn = module.assert(Withdrawn, true, Reads::Withdrawn).await;
            assert!(withdrawn.reason.contains("stored state hash"));
        } else {
            module.assert_reads(Reads::Unavailable).await;
        }
    }
}

#[tokio::test]
async fn pinned_start_checks_each_condition_independently() {
    let (module, _) = pinned(KID, true).await;
    let mut module = module.restart(|path| execute(&path.join(STORE),
        "UPDATE era SET value_json = '\"edited\"' WHERE fact_key = 'model.name' AND boundary_at_ms = (SELECT max(boundary_at_ms) FROM era WHERE fact_key = 'model.name')"));
    offline(&mut module);
    assert!(
        !module.quick().await,
        "a copied hash did not check the actual rows"
    );
    module.assert_reads(Reads::Unavailable).await;

    let (mut module, _) = pinned(KID, true).await;
    module.fixture.pinned_start_key = None;
    module = module.restart(|_| ());
    assert!(!module.quick().await);
    module.assert_reads(Reads::Unavailable).await;

    let (mut module, _) = pinned(KID, true).await;
    module.fixture.serve_keys(2, &[model_key(NEW, false, None)]);
    assert!(!module.quick().await);
    module.assert_reads(Reads::Unavailable).await;

    let (mut module, _) = pinned(KID, true).await;
    module.fixture.serve_keys(
        2,
        &[
            model_key(KID, false, None),
            model_key(NEW, true, Some(module.fixture.cutoff_two())),
        ],
    );
    assert!(!module.quick().await);
    module.assert_reads(Reads::Unavailable).await;

    let (module, _) = pinned(KID, true).await;
    let mut module = module.restart(|path| {
        let file = path.join(PINNED);
        let mut record: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        record["id"] = json!("0".repeat(32));
        crate::files::replace_json(&file, &record).unwrap();
    });
    assert!(!module.quick().await);
    module.assert_reads(Reads::Unavailable).await;
}

#[tokio::test]
async fn pinned_start_withdraws_when_the_list_closes_the_fixed_key() {
    let (mut module, trust) = pinned(KID, true).await;
    assert!(module.quick().await);
    assert_kept(&module, &trust).await;
    let closed = module.fixture.sign_keys(
        2,
        &[model_key(KID, true, None), model_key(NEW, false, None)],
    );
    let replies = Arc::clone(&module.fixture.replies);
    let published = std::sync::atomic::AtomicBool::new(false);
    let result = module
        .poller
        .poll_with_progress(&module.store, move |event| {
            if event == ProgressEvent::Verified
                && !published.swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                serve_list(&replies, &closed);
            }
        })
        .await;
    assert!(result.is_err());
    let withdrawal = module.assert(Withdrawn, true, Reads::Withdrawn).await;
    assert!(withdrawal.reason.contains("fixed signing key"));
}

/// The model store goes on sending the older list, or can't be reached.
#[tokio::test]
async fn pinned_start_withdraws_when_only_the_daemon_closes_the_fixed_key() {
    for (is_serving, is_online) in [(false, false), (false, true), (true, false), (true, true)] {
        let (mut module, trust) = pinned(KID, true).await;
        module.take(BASE);
        if !is_online {
            // This starts a new poller.
            offline(&mut module);
        }
        if is_serving {
            assert!(module.quick().await);
            assert_kept(&module, &trust).await;
        }
        let closed = [model_key(KID, true, None), model_key(NEW, false, None)];
        let daemon = Daemon::new();
        module.poller.use_daemon_lists(daemon.clone());
        daemon.offer(&module.fixture.sign_keys(2, &closed));
        assert!(!module.tick().await);
        let after = module.assert(Withdrawn, true, Reads::Withdrawn).await;
        assert_eq!(after.key_list_seq, 2);
        assert_ne!(after.id, trust.id);
        // The older list doesn't open the reads again, also without the daemon.
        module = module.restart(|_| ());
        module.quick().await;
        module.tick().await;
        module.assert(Withdrawn, true, Reads::Withdrawn).await;
    }
}

#[tokio::test]
async fn pinned_start_accepts_the_fixed_public_key_under_another_list_name() {
    let (mut module, trust) = pinned(KID, true).await;
    let mut alias = model_key(KID, false, None);
    alias["key_id"] = json!("another-name-for-the-fixed-key");
    module.fixture.serve_keys(2, &[alias]);
    assert!(module.quick().await);
    assert_kept(&module, &trust).await;
}

#[tokio::test]
async fn pinned_start_can_confirm_the_stored_release_with_the_head() {
    let (mut module, trust) = pinned(KID, true).await;
    module.take(RELEASE);
    assert!(module.quick().await);
    assert_kept(&module, &trust).await;
    assert!(module.tick().await);
    assert_eq!(module.public().id, trust.id);
}

#[tokio::test]
async fn pinned_start_keeps_a_release_of_an_active_successor_over_a_restart() {
    let (mut module, trust) = pinned(KID, true).await;
    assert!(module.quick().await);
    module.fixture.next(NEW, None);
    module.fixture.head(2, NEW);
    let base = module.take(BASE);
    assert!(module.quick().await);
    assert_eq!(module.cursor(), 3);
    assert_kept(&module, &trust).await;
    // The successor signed what is stored now. That doesn't contradict the rows,
    // and the replay checks the signer.
    module = module.restart(|_| ());
    assert!(module.quick().await);
    assert_kept(&module, &trust).await;
    module.fixture.object(BASE, base);
    assert!(module.tick().await);
    assert_eq!(module.public().id, trust.id);
}

#[tokio::test]
async fn pinned_start_withdraws_when_history_does_not_reach_the_served_release() {
    let (mut module, trust) = pinned(KID, true).await;
    assert!(module.quick().await);
    assert_kept(&module, &trust).await;
    // The complete history is correctly attested but its contents were changed
    // to end before the release that it is supposed to contain.
    let mut history = module
        .fixture
        .snapshot
        .history_attestation
        .as_ref()
        .unwrap()
        .body
        .clone();
    history.history.pop().unwrap();
    module.fixture.attest(history, KID);
    assert!(!module.tick().await);
    let withdrawn = module.assert(Withdrawn, true, Reads::Withdrawn).await;
    assert!(
        withdrawn.reason.contains("published history"),
        "{withdrawn:?}"
    );
}

async fn before_swap(different: bool) -> (Module, CatalogTrust) {
    let (module, trust) = pinned(KID, true).await;
    let mut module = module.restart(|path| {
        execute(
            &path.join(STORE),
            if different {
                "UPDATE plan_price_era SET minor_units = 1"
            } else {
                // Same answers, different fingerprint until the rows are replaced.
                "UPDATE plan_price_era SET id = id + 100"
            },
        )
    });
    assert!(module.quick().await);
    module.vault.watch(module.dir.path());
    (module, trust)
}

#[tokio::test]
async fn pinned_start_restarts_at_each_write_in_both_endings() {
    for different in [false, true] {
        let (mut model, _) = before_swap(different).await;
        let watch = Watch::new(model.dir.path(), None);
        assert!(model.tick().await, "{}", model.issue());
        let writes = watch.seen();
        for (point, has_vault, has_new_rows) in [
            ("put vault", false, false),
            ("commit store.db", true, false),
            ("after commit store.db", true, true),
        ] {
            let at = writes
                .iter()
                .position(|write| write == point)
                .unwrap_or_else(|| panic!("{point}: {writes:?}"));
            let (mut module, trust) = before_swap(different).await;
            let watch = Watch::new(module.dir.path(), Some((at, Fault::Stop)));
            module.tick().await;
            assert_eq!(module.vault.bytes().is_some(), has_vault, "{point}");
            assert_eq!(module.public(), trust, "public file changed at {point}");
            let column = if different { "minor_units" } else { "id" };
            let old = if different { 1 } else { 101 };
            let value = module::number(module.store.path(), &format!("SELECT {column} FROM plan_price_era WHERE provider_id = 'zeta' AND tier = 'team'"));
            assert_eq!(value != old, has_new_rows, "{point}");
            drop(watch);
            module = module.restart(|_| ());
            assert_eq!(module.quick().await, !has_vault, "{point}");
            assert!(module.tick().await, "{point}: {}", module.issue());
            assert_eq!(module.public().id == trust.id, !different, "{point}");
            assert_eq!(module.public().state, Verified);
        }
    }
}

#[tokio::test]
async fn pinned_start_failed_swap_keeps_serving_under_the_old_id_and_retries() {
    let (mut model, _) = before_swap(true).await;
    let watch = Watch::new(model.dir.path(), None);
    assert!(model.tick().await);
    let at = watch
        .seen()
        .iter()
        .position(|write| write == "commit store.db")
        .unwrap();
    let (mut module, trust) = before_swap(true).await;
    let watch = Watch::new(module.dir.path(), Some((at, Fault::Full)));
    assert!(!module.tick().await);
    assert_eq!(module.assert(Verified, true, Reads::Served).await, trust);
    drop(watch);
    module.machine.pass(1);
    assert!(module.tick().await, "{}", module.issue());
    assert_ne!(module.public().id, trust.id);
}

#[tokio::test]
async fn pinned_start_requires_the_pinned_record_and_an_empty_readable_vault() {
    for missing in [PINNED, TRUST, "both"] {
        let (module, _) = pinned(KID, true).await;
        let mut module = module.restart(|path| {
            for name in [PINNED, TRUST]
                .into_iter()
                .filter(|name| *name == missing || missing == "both")
            {
                std::fs::remove_file(path.join(name)).unwrap();
            }
        });
        assert!(!module.quick().await, "opened without {missing}");
        module.assert_reads(Reads::Unavailable).await;
    }
    let (mut module, _) = pinned(KID, true).await;
    module.vault.set(Some(b"not a catalog record".to_vec()));
    assert!(!module.quick().await);
    module.assert_reads(Reads::Unavailable).await;
}
