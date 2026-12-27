//! The signing key list that the daemon sends over the module's own connection.

use super::{
    fake_daemon::{
        offline_source, serve_catalog, sign_key_list, stop, trust_root, FakeDaemon, KEY_ID,
    },
    Source,
};
use fusiform_protocol::{read_catalog_trust, CatalogTrustState};
use serde_json::{json, Value};
use std::time::Duration;
use subc_protocol::{ErrorBody, Frame, FrameType};
use tokio::{
    task::JoinHandle,
    time::{sleep, timeout},
};

const OP: &str = "trust.keys_get";

/// A module that trusts [`trust_root`], and the model store it reads.
async fn start(ops: &[&str], stored_list: Vec<u8>) -> (FakeDaemon, JoinHandle<()>) {
    let (url, catalog) = serve_catalog(Some(stored_list)).await;
    let source = Source::with_trust_root(url, trust_root(), None);
    (FakeDaemon::start(ops, &[], source).await, catalog)
}

fn active_list() -> Vec<u8> {
    sign_key_list(1, &[(KEY_ID, "active")])
}

fn local(list: Option<Vec<u8>>) -> Value {
    json!({"op": OP, "source": "local", "envelope": list.map(|list| String::from_utf8(list).unwrap())})
}

async fn read_catalog(daemon: &mut FakeDaemon) -> Frame {
    daemon
        .call_tool(&json!({"name": "catalog.get", "arguments": {"provider_id": "zeta"}}))
        .await
}

async fn expect_served(mut daemon: FakeDaemon, catalog: JoinHandle<()>) {
    daemon.expect_healthy().await;
    daemon.bind_tool_route().await;
    let reply = read_catalog(&mut daemon).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{reply:?}");
    daemon.finish().await;
    stop(catalog).await;
}

#[tokio::test]
async fn daemon_key_list_stops_reads_while_the_model_store_is_down() {
    let (mut daemon, catalog) = start(&[OP], active_list()).await;
    // One request with the first poll, and one before the installation is used.
    for _ in 0..2 {
        let request = daemon.request(OP).await;
        assert_eq!(request.body, br#"{"op":"trust.keys_get"}"#);
        daemon
            .send(FrameType::Response, request.header.corr, &local(None))
            .await;
    }
    daemon.expect_healthy().await;
    daemon.bind_tool_route().await;
    let reply = read_catalog(&mut daemon).await;
    assert_eq!(reply.header.ty, FrameType::Response, "{reply:?}");

    stop(catalog).await;
    // The next ordinary poll is a minute away.
    daemon.signals.record_daemon_reconnect();
    let request = daemon.request(OP).await;
    let withdrawing = sign_key_list(2, &[(KEY_ID, "retired")]);
    let answer = local(Some(withdrawing));
    daemon
        .send(FrameType::Response, request.header.corr, &answer)
        .await;
    // Reads stop first, and the withdrawal is named a moment later. Nothing is served
    // in between.
    let mut stopped = false;
    timeout(Duration::from_secs(20), async {
        loop {
            let reply = read_catalog(&mut daemon).await;
            if reply.header.ty == FrameType::Error {
                stopped = true;
                let refusal: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
                if refusal.code == "catalog_withdrawn" {
                    break;
                }
                assert_eq!(refusal.code, "unavailable");
            } else {
                assert!(!stopped, "served after reads had stopped");
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the withdrawal is named");
    // Reads are refused before the file that tells other programs is replaced.
    let file = daemon.dir.join("catalog-trust.json");
    let trust = timeout(Duration::from_secs(20), async {
        loop {
            match read_catalog_trust(&file) {
                Ok(trust) if trust.state == CatalogTrustState::Withdrawn => break trust,
                _ => sleep(Duration::from_millis(5)).await,
            }
        }
    })
    .await
    .expect("the trust file names the withdrawal");
    assert_eq!(trust.key_list_seq, 2);
    daemon.finish().await;
}

#[tokio::test]
async fn daemon_key_list_is_refreshed_for_a_signer_the_model_store_does_not_name() {
    let older = sign_key_list(1, &[("other-key", "active")]);
    let (mut daemon, catalog) = start(&[OP], older).await;
    let request = daemon.request(OP).await;
    daemon
        .send(FrameType::Response, request.header.corr, &local(None))
        .await;
    let request = daemon.request(OP).await;
    assert_eq!(request.body, br#"{"op":"trust.keys_get","refresh":true}"#);
    let newer = sign_key_list(2, &[("other-key", "active"), (KEY_ID, "active")]);
    let mut answer = local(Some(newer));
    answer.as_object_mut().unwrap().remove("source");
    answer["refresh"] = json!("advanced");
    daemon
        .send(FrameType::Response, request.header.corr, &answer)
        .await;
    // The list may have changed during the installation.
    let request = daemon.request(OP).await;
    daemon
        .send(FrameType::Response, request.header.corr, &local(None))
        .await;
    expect_served(daemon, catalog).await;
}

#[tokio::test]
async fn daemon_without_the_key_list_call_is_not_asked() {
    let (mut daemon, catalog) = start(&["catalog.update"], active_list()).await;
    daemon.expect_healthy().await;
    daemon.expect_nothing_sent().await;
    expect_served(daemon, catalog).await;
}

#[tokio::test]
async fn daemon_key_list_error_leaves_the_model_store_as_the_source() {
    let (mut daemon, catalog) = start(&[OP], active_list()).await;
    for _ in 0..2 {
        let request = daemon.request(OP).await;
        let error = ErrorBody::new("busy", "the signing key list store is busy");
        daemon
            .send(FrameType::Error, request.header.corr, &error)
            .await;
    }
    expect_served(daemon, catalog).await;
}

#[tokio::test]
async fn daemon_that_never_answers_leaves_the_model_store_as_the_source() {
    let (mut daemon, catalog) = start(&[OP], active_list()).await;
    for _ in 0..2 {
        daemon.request(OP).await;
    }
    expect_served(daemon, catalog).await;
}

#[tokio::test]
async fn a_source_with_pinned_keys_never_asks_the_daemon_for_a_key_list() {
    assert!(!Source::default().uses_key_list());
    let mut daemon = FakeDaemon::start(&[OP], &[], offline_source()).await;
    daemon.signals.record_daemon_reconnect();
    timeout(Duration::from_secs(20), async {
        while daemon.signals.store_poll_error().is_none() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first poll ends");
    daemon.expect_nothing_sent().await;
    daemon.finish().await;
}
