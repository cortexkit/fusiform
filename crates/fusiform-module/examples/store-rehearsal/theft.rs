//! Rehearse the theft of a release signing key with the real archive.
//!
//! The published archive up to its newest snapshot is copied. A second test key
//! signs made-up releases after it, like a thief. A second key list then cuts
//! that key off at the snapshot, and a third key continues after a gap.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ed25519_dalek::{Signer as _, SigningKey};
use fusiform_module::{
    serve_request,
    signals::Signals,
    source::{validate_store, Source},
    store_poll::catalog_tls_config,
};
use fusiform_protocol::TOOL_GET;
use fusiform_release::{
    build_release_with_jumps, sha256, sign_envelope, sign_head, upstream_state_hash, ChangeOp,
    Head, HeadBody, HistoryAttestation, Jumps, ReleaseEnvelope, Snapshot, Upstream,
};
use fusiform_store::CatalogStore;
use serde_json::{json, value::RawValue, Value};
use subc_client_rs::HandlerOutcome;

use super::{descriptor, peak_rss_kib, rehearsal_root, FileVault, Result};

const KEY_LIST: &str = ".well-known/cortexkit-keys.json";
const THIEF: (&str, u8) = ("rehearsal-thief", 8);
const REPLACEMENT: (&str, u8) = ("rehearsal-replacement", 9);
const STAGES: [&str; 3] = ["cutoff", "thief", "after"];
/// A dropped number can never be used again, so leave a visible gap.
const GAP: u64 = 10;
const WAIT: Duration = Duration::from_secs(20 * 60);

fn key((_, seed): (&str, u8)) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn save(folder: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = folder.join(name);
    fs::create_dir_all(path.parent().ok_or("a file needs a folder")?)?;
    Ok(fs::write(path, bytes)?)
}

fn sign_list(seq: u64, keys: &[Value]) -> Result<Vec<u8>> {
    let document = json!({"format": "cortexkit-keys/v1", "seq": seq,
        "issued_at": "2026-12-01T00:00:00Z", "keys": keys})
    .to_string();
    let (root, key) = rehearsal_root();
    let signature = key.sign(&cortexkit_trust::issuer::signing_input(document.as_bytes()));
    Ok(serde_json::to_vec(
        &json!({"document": document, "key_id": root.key_id,
        "signature": hex::encode(signature.to_bytes())}),
    )?)
}

/// The state behind the last release, from which the next one is built.
#[derive(Clone)]
struct Publisher {
    upstream: Upstream,
    curation: Value,
    envelope: ReleaseEnvelope,
    snapshot: u64,
    jumps: Jumps,
}

impl Publisher {
    fn release(
        &mut self,
        folder: &Path,
        signer: (&str, u8),
        number: u64,
        op: Option<ChangeOp>,
    ) -> Result<()> {
        let base = self.envelope.upstream_hash;
        if let Some(ChangeOp::Set {
            provider,
            model,
            fact,
            value,
        }) = &op
        {
            self.upstream
                .get_mut(provider)
                .and_then(|provider| provider.models.get_mut(model))
                .ok_or("the changed model is not in the snapshot")?
                .insert(fact.clone(), value.clone());
        }
        let summary = json!({"base_upstream_hash": base, "ops": Vec::from_iter(op),
            "upstream_hash": upstream_state_hash(&self.upstream)});
        let release = build_release_with_jumps(
            &serde_json::to_vec(&summary)?,
            &serde_json::to_vec(&self.curation)?,
            &serde_json::to_vec(&self.envelope)?,
            number,
            self.envelope.published_at_ms + 60_000,
            self.envelope.upstream_observed_at_ms + 60_000,
            &self.jumps,
        )
        .map_err(|refusal| format!("{refusal:?}"))?;
        let mut release: Value = serde_json::from_slice(&release)?;
        self.envelope = serde_json::from_value(release["envelope"].clone())?;
        let signatures = sign_envelope(&self.envelope, signer.0, &key(signer))
            .map_err(|error| format!("{error:?}"))?;
        release["signatures"] = serde_json::to_value(signatures)?;
        save(
            folder,
            &format!("v1/releases/{number}"),
            &serde_json::to_vec(&release)?,
        )
    }

    fn curate(&mut self, change: impl FnOnce(&mut Value) -> Result<()>) -> Result<()> {
        let version = self.curation["version"].as_u64().ok_or("no version")?;
        self.curation["version"] = json!(version + 1);
        change(&mut self.curation["vendor_facts"])
    }

    fn head(&self, folder: &Path, signer: (&str, u8)) -> Result<()> {
        let head = HeadBody {
            release: NonZeroU64::new(self.envelope.release).ok_or("release 0")?,
            latest_snapshot: self.snapshot,
            state_hash: self.envelope.state_hash,
            published_at_ms: self.envelope.published_at_ms,
        };
        let signatures =
            sign_head(&head, signer.0, &key(signer)).map_err(|error| format!("{error:?}"))?;
        save(
            folder,
            "v1/head",
            &serde_json::to_vec(&Head { head, signatures })?,
        )
    }
}

fn set(model: &(String, String), fact: &str, value: Value) -> Option<ChangeOp> {
    Some(ChangeOp::Set {
        provider: model.0.clone(),
        model: model.1.clone(),
        fact: fact.into(),
        value,
    })
}

/// Copy a row of a curated list and change it.
fn copy_row(
    rows: &mut Value,
    wanted: impl Fn(&Value) -> bool,
    change: impl FnOnce(&mut Value),
) -> Result<()> {
    let rows = rows.as_array_mut().ok_or("curated rows are not a list")?;
    let mut row = rows
        .iter()
        .find(|row| wanted(row))
        .ok_or("no curated row to copy")?
        .clone();
    change(&mut row);
    rows.push(row);
    Ok(())
}

/// Copy the archive at `base` and write the store before, during and after the
/// theft into `folder`.
pub(super) async fn write(base: &str, folder: &Path) -> Result<()> {
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(catalog_tls_config())
        .user_agent(concat!("ck-fusiform/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let base = base.trim_end_matches('/');
    let common = folder.join("common");
    let fetch = async |name: &str| -> Result<Vec<u8>> {
        let reply = client.get(format!("{base}/{name}")).send().await?;
        let bytes = reply.error_for_status()?.bytes().await?.to_vec();
        if name != "v1/head" {
            save(&common, name, &bytes)?;
        }
        Ok(bytes)
    };
    let head: Head = serde_json::from_slice(&fetch("v1/head").await?)?;
    let cutoff = head.head.latest_snapshot;
    let bytes = fetch(&format!("v1/snapshots/{cutoff}")).await?;
    fetch("v1/releases/1").await?;

    #[derive(serde::Deserialize)]
    struct Raw {
        history_attestation: Box<RawValue>,
        state: RawState,
    }
    #[derive(serde::Deserialize)]
    struct RawState {
        curation_set: Value,
    }
    let raw: Raw = serde_json::from_slice(&bytes)?;
    let attested = raw.history_attestation.get();
    let attestation: HistoryAttestation = serde_json::from_str(attested)?;
    for file in &attestation.body.history {
        fetch(&format!("v1/history/{}", file.file)).await?;
    }
    let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
    let evidence = json!({"release": cutoff, "state_hash": snapshot.envelope.state_hash,
        "snapshot_sha256": sha256(&bytes), "history_sha256": sha256(attested.as_bytes())});
    let jumps = Jumps::new([(THIEF.0.to_owned(), cutoff, snapshot.envelope.state_hash)]);
    let mut priced = snapshot.state.upstream.iter().flat_map(|(provider, row)| {
        row.models
            .iter()
            .filter(|(_, facts)| {
                facts
                    .get("rate.input")
                    .is_some_and(|rate| rate["state"] == "priced" && rate["units"] != json!(0))
            })
            .map(move |(model, _)| (provider.clone(), model.clone()))
    });
    let (stolen, honest) = priced
        .next()
        .zip(priced.last())
        .ok_or("the snapshot has no priced models")?;
    let price =
        |units: u64| json!({"currency": "USD", "exponent": 9, "state": "priced", "units": units});
    let at_cutoff = Publisher {
        upstream: snapshot.state.upstream,
        curation: raw.state.curation_set,
        envelope: snapshot.envelope,
        snapshot: cutoff,
        jumps,
    };

    let Source { url, keys, .. } = Source::default();
    let (_, pinned) = validate_store(&url, &keys)?;
    let entry = |kid: &str, public: &[u8], state: &str| {
        json!({"purpose": "models-release", "key_id": kid, "state": state,
            "public_key": hex::encode(public)})
    };
    let mut listed: Vec<Value> = pinned
        .iter()
        .map(|(kid, key)| entry(kid, key.as_bytes(), "active"))
        .collect();
    let test_key = |signer: (&str, u8), state: &str| {
        entry(signer.0, key(signer).verifying_key().as_bytes(), state)
    };
    listed.push(test_key(THIEF, "active"));
    let before = sign_list(1, &listed)?;
    listed.pop();
    let mut closed = test_key(THIEF, "compromised");
    closed["cutoff"] = evidence;
    listed.extend([closed, test_key(REPLACEMENT, "active")]);
    let after = sign_list(2, &listed)?;

    let [at, thief, recovered] = STAGES.map(|stage| folder.join(stage));
    save(&at, KEY_LIST, &before)?;
    at_cutoff.head(&at, THIEF)?;

    save(&thief, KEY_LIST, &before)?;
    let mut chain = at_cutoff.clone();
    chain.release(
        &thief,
        THIEF,
        cutoff + 1,
        set(&stolen, "rate.input", price(1)),
    )?;
    let two_months_before = chain.envelope.published_at_ms - 60 * 86_400_000;
    chain.curate(|documents| {
        copy_row(
            &mut documents["plan-prices"]["cells"],
            |cell| cell["price"]["minor_units"].is_number(),
            |cell| {
                cell["boundary_at_ms"] = json!(two_months_before);
                cell["price"]["minor_units"] = json!(100);
            },
        )
    })?;
    chain.release(&thief, THIEF, cutoff + 2, None)?;
    chain.curate(|documents| {
        copy_row(
            &mut documents["model-aliases"]["aliases"],
            |_| true,
            |alias| alias["model_id"] = json!("rehearsal-thief-alias"),
        )
    })?;
    chain.release(&thief, THIEF, cutoff + 3, None)?;
    chain.head(&thief, THIEF)?;
    let stolen_head = chain.envelope.release;

    save(&recovered, KEY_LIST, &after)?;
    let mut chain = at_cutoff;
    let first = cutoff + GAP;
    chain.release(
        &recovered,
        REPLACEMENT,
        first,
        set(&honest, "rate.input", price(2)),
    )?;
    chain.release(
        &recovered,
        REPLACEMENT,
        first + 1,
        set(&honest, "model.name", json!("Rehearsal")),
    )?;
    chain.head(&recovered, REPLACEMENT)?;
    let plan = json!({"model": stolen, "heads":
        {"cutoff": cutoff, "thief": stolen_head, "after": first + 1}});
    save(folder, "plan.json", &serde_json::to_vec(&plan)?)?;
    println!("Wrote the theft: {plan}");
    Ok(())
}

/// The stage that is served, and when the second key list was first sent.
struct Served {
    stage: &'static str,
    list_sent: Option<Instant>,
    requests: Vec<String>,
}

fn answer(mut client: TcpStream, folder: &Path, served: &Mutex<Served>) -> std::io::Result<()> {
    let mut input = BufReader::new(client.try_clone()?);
    let mut line = String::new();
    input.read_line(&mut line)?;
    let name = line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_owned();
    while line != "\r\n" && !line.is_empty() {
        line.clear();
        input.read_line(&mut line)?;
    }
    let stage = {
        let mut served = served.lock().unwrap_or_else(|p| p.into_inner());
        served.requests.push(name.clone());
        served.stage
    };
    let found = [stage, "common"]
        .iter()
        .find_map(|part| fs::File::open(folder.join(part).join(&name)).ok());
    let Some(mut file) = found else {
        return client.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    };
    let tag = if name == KEY_LIST {
        format!(
            "ETag: \"{}\"\r\n",
            sha256(&fs::read(folder.join(stage).join(&name))?)
        )
    } else {
        String::new()
    };
    let length = file.metadata()?.len();
    write!(
        client,
        "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n{tag}Connection: close\r\n\r\n"
    )?;
    // Files are copied in pieces, so that they do not count as the module's memory.
    std::io::copy(&mut file, &mut client)?;
    if name == KEY_LIST && stage == "after" {
        let mut served = served.lock().unwrap_or_else(|p| p.into_inner());
        served.list_sent.get_or_insert_with(Instant::now);
    }
    Ok(())
}

fn serve(folder: PathBuf, stage: &'static str) -> Result<(String, Arc<Mutex<Served>>)> {
    let server = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/", server.local_addr()?);
    let served = Arc::new(Mutex::new(Served {
        stage,
        list_sent: None,
        requests: Vec::new(),
    }));
    let state = Arc::clone(&served);
    std::thread::spawn(move || {
        for client in server.incoming().flatten() {
            if let Err(error) = answer(client, &folder, &state) {
                eprintln!("rehearsal server: {error}");
            }
        }
    });
    Ok((url, served))
}

/// The database of one rehearsal computer, which belongs to its folder's name.
pub(super) fn open(data_dir: &Path) -> Result<CatalogStore> {
    let name = data_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("data directory name must be UTF-8")?;
    Ok(CatalogStore::open_for_store(&descriptor(
        &data_dir.join("catalog.db"),
        format!("{name}-theft"),
    )?)?)
}

fn applied(store: &CatalogStore) -> Result<u64> {
    Ok(store
        .latest_store_release()?
        .map_or(0, |cursor| cursor.release))
}

/// Run one computer through the recovery. It starts at `start`, or as a fresh
/// installation if that is `after`.
pub(super) async fn run(folder: &Path, data_dir: &Path, start: &str) -> Result<()> {
    let start = STAGES
        .into_iter()
        .find(|stage| *stage == start)
        .ok_or("the start must be cutoff, thief or after")?;
    fs::create_dir_all(data_dir)?;
    let plan: Value = serde_json::from_slice(&fs::read(folder.join("plan.json"))?)?;
    let head = |stage: &str| plan["heads"][stage].as_u64().ok_or("unreadable plan");
    let (url, served) = serve(folder.into(), start)?;
    let store = Arc::new(open(data_dir)?);
    let mut poller =
        Source::with_trust_root(url.clone(), rehearsal_root().0, None).into_poller()?;
    poller.use_vault(FileVault::beside(data_dir));
    let signals = Arc::new(Signals::for_store(url));
    signals.catalog_trust.start(
        data_dir.join("catalog-trust.json"),
        poller.trust_root(),
        &store,
        1,
    )?;
    signals.store_opened();
    let started = Instant::now();
    tokio::spawn(poller.run(Arc::clone(&store), Arc::clone(&signals), || {}));

    let request = json!({"name": TOOL_GET, "arguments":
        {"provider_id": plan["model"][0], "model_id": plan["model"][1]}});
    let request = serde_json::to_vec(&request)?;
    let read = async || {
        let answer = serve_request(Arc::clone(&store), Arc::clone(&signals), request.clone()).await;
        matches!(answer, HandlerOutcome::Response(_))
    };
    let wait = async |release: u64, refused: &mut Vec<(Instant, bool)>| -> Result<()> {
        let from = Instant::now();
        loop {
            let ok = read().await;
            if refused.last().is_none_or(|(_, last)| *last != ok) {
                refused.push((Instant::now(), ok));
            }
            if ok && applied(&store)? == release {
                return Ok(());
            }
            if from.elapsed() > WAIT {
                return Err(format!(
                    "still at release {} after {WAIT:?}: {:?}",
                    applied(&store)?,
                    signals.store_poll_error()
                )
                .into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    wait(head(start)?, &mut Vec::new()).await?;
    let peak = || peak_rss_kib().map_or_else(|| "unavailable".into(), |n| format!("{n} KiB"));
    println!(
        "{start}: release {} after {:.3} s, process peak RSS {}",
        applied(&store)?,
        started.elapsed().as_secs_f64(),
        peak()
    );
    if start != "after" {
        // Linux then measures the highest memory use from here on.
        let _ = fs::write("/proc/self/clear_refs", "5");
        let idle = peak();
        {
            let mut served = served.lock().map_err(|error| error.to_string())?;
            served.stage = "after";
            served.requests.clear();
        }
        let mut reads = Vec::new();
        wait(head("after")?, &mut reads).await?;
        let done = Instant::now();
        let served = served.lock().map_err(|error| error.to_string())?;
        let list = served.list_sent.ok_or("the second key list was not read")?;
        let since = |at: Instant| at.saturating_duration_since(list).as_secs_f64();
        for (at, ok) in &reads {
            let state = if *ok { "served" } else { "refused" };
            println!("  reads {state} from {:.3} s", since(*at));
        }
        println!(
            "{start} -> after: release {} {:.3} s after the key list arrived, \
             process peak RSS {} (idle {idle}), {} requests",
            applied(&store)?,
            since(done),
            peak(),
            served.requests.len(),
        );
    }
    let trust = fusiform_protocol::read_catalog_trust(&data_dir.join("catalog-trust.json"));
    println!("Trust file: {trust:?}");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let health = fusiform_module::health::report(&signals, i64::try_from(now.as_millis())?);
    println!("Health: {:?} {:?}", health.status, health.detail);
    Ok(())
}

/// Compare every signed row of two computers. Only the time at which a computer
/// applied a release may differ.
pub(super) fn compare_rows(first: &Path, second: &Path) -> Result<usize> {
    let db =
        rusqlite::Connection::open_with_flags(first, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute("ATTACH ?1 AS other", [second.to_str()])?;
    let mut findings = 0;
    for table in fusiform_store::signed_tables() {
        let mut columns = db.prepare(&format!("PRAGMA main.table_info({table})"))?;
        let columns: Vec<String> = columns
            .query_map([], |row| row.get(1))?
            .collect::<std::result::Result<_, _>>()?;
        let columns: Vec<_> = columns
            .into_iter()
            .filter(|name| !(table == "store_release" && name == "applied_at_ms"))
            .collect();
        let columns = columns.join(",");
        let count =
            |sql: String| -> rusqlite::Result<i64> { db.query_row(&sql, [], |row| row.get(0)) };
        let only = |here: &str, there: &str| {
            count(format!(
                "SELECT count(*) FROM (SELECT {columns} FROM {here}.{table} \
                 EXCEPT SELECT {columns} FROM {there}.{table})"
            ))
        };
        let (left, right) = (only("main", "other")?, only("other", "main")?);
        println!(
            "ROWS {table}: {} and {}; only in the first {left}, only in the second {right}",
            count(format!("SELECT count(*) FROM main.{table}"))?,
            count(format!("SELECT count(*) FROM other.{table}"))?,
        );
        findings += usize::from(left + right != 0);
    }
    Ok(findings)
}
