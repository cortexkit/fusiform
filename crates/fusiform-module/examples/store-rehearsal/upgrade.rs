//! Rehearse the fixed-key to key-list transition on a disposable store copy.

use std::{
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use fusiform_core::SourceId;
use fusiform_module::signals::Signals;
use fusiform_protocol::{read_catalog_trust, CatalogTrustState};

use super::{descriptor, peak_rss_kib, CatalogStore, FileVault, Result, Source};

const STORE: &str = "store.db";
const TRUST: &str = "catalog-trust.json";

pub(super) async fn seed(data_dir: &Path) -> Result<()> {
    fs::create_dir_all(data_dir)?;
    if fs::read_dir(data_dir)?.next().is_some() {
        return Err("the pinned seed needs an empty data directory".into());
    }
    let source = Source::default();
    let signals = Signals::for_store(source.url.clone());
    let store = Arc::new(CatalogStore::open_for_store(&descriptor(
        &data_dir.join(STORE),
        "default".into(),
    )?)?);
    let release = source.into_poller()?.poll(&store).await?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    signals.catalog_trust.start(
        data_dir.join(TRUST),
        None,
        &store,
        i64::try_from(now.as_millis())?,
    )?;
    println!("Installed release {release} under the fixed key");
    Ok(())
}

pub(super) async fn run(data_dir: &Path) -> Result<()> {
    tracing_subscriber::fmt()
        .without_time()
        .with_max_level(tracing::Level::INFO)
        .init();
    let path = data_dir.join(TRUST);
    let before = read_catalog_trust(&path)?;
    if before.state != CatalogTrustState::Verified
        || before.key_list_seq != 0
        || !data_dir.join("catalog-trust-record.json").is_file()
        || !data_dir.join(STORE).is_file()
        || data_dir.join("vault-record").exists()
    {
        return Err(
            "provide a disposable fixed-key store with both trust files and no vault record".into(),
        );
    }
    let started = Instant::now();
    let store = Arc::new(CatalogStore::open_for_store(&descriptor(
        &data_dir.join(STORE),
        "default".into(),
    )?)?);
    let cursor = store
        .latest_store_release()?
        .ok_or("the pinned store is empty")?;
    let source = Source::production();
    let signals = Arc::new(Signals::for_store(source.url.clone()));
    let mut poller = source.into_poller()?;
    let vault = FileVault::beside(data_dir);
    poller.use_vault(vault.clone());
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    poller.block_unproven_start(&signals, cursor.release);
    signals.record_store_applied_release(cursor.release);
    signals.catalog_trust.start(
        path.clone(),
        poller.trust_root(),
        &store,
        i64::try_from(now.as_millis())?,
    )?;
    signals.store_opened();
    signals.adopt_records(&store, SourceId::ModelsDev);

    let (ready, opened) = tokio::sync::oneshot::channel();
    let running = tokio::spawn(poller.run(store, signals, move || {
        let _ = ready.send(started.elapsed());
    }));
    let result = tokio::time::timeout(Duration::from_secs(600), async {
        let opened = opened.await?;
        println!("Reads open: {:.3} s", opened.as_secs_f64());
        loop {
            if let Ok(after) = read_catalog_trust(&path) {
                if after.state == CatalogTrustState::Verified
                    && after.key_list_seq > 0
                    && vault.record().is_some()
                {
                    println!("Proof done: {:.3} s", started.elapsed().as_secs_f64());
                    println!("Trust id stayed: {}", before.id == after.id);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await;
    running.abort();
    let _ = running.await;
    match peak_rss_kib() {
        Some(kib) => println!("Peak process RSS: {kib} KiB"),
        None => println!("Peak process RSS unavailable; on macOS, run under /usr/bin/time -l"),
    }
    result??;
    Ok(())
}
