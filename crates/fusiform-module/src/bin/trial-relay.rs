#![forbid(unsafe_code)]

//! Feeds trial builds of `ck-fusiform` and the CortexKit service.
//!
//! The relay signs the key lists and, when there is a replacement key, the model
//! head. It passes through other files from the real store unchanged. Both private
//! keys are in this file on purpose. Only a trial build trusts them.
//!
//! `trial-relay serve` answers requests. Commands that change what it serves write
//! one state file, which is read again for each request.
//! scripts/trial-key-list/README.md explains the states.

use std::{
    collections::HashMap,
    env, fs,
    io::{self, Write as _},
    num::NonZeroU64,
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant},
};

use cortexkit_trust::issuer;
use ed25519_dalek::{Signer as _, SigningKey};
use fusiform_module::{
    source::{validate_store, Source},
    store_poll::catalog_tls_config,
    trial,
};
use fusiform_release::{sha256, sign_head, Head, HeadBody, ReleaseEnvelope};
use reqwest::{header, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{tcp::OwnedWriteHalf, TcpListener, TcpStream},
    sync::Mutex,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const TRIAL_ROOT_SEED: &[u8; 32] = b"public trial root, do not trust!";
const TRIAL_KEY_SEED: &[u8; 32] = b"public trial key 2, don't trust!";
const TRIAL_KEY_ID: &str = "public-trial-models-2";

const KEY_LIST: &str = "/.well-known/cortexkit-keys.json";
const HEAD: &str = "/v1/head";
/// Request headers that change what the real store answers.
const ASKED: [header::HeaderName; 2] = [header::ACCEPT_ENCODING, header::IF_NONE_MATCH];
/// Reply headers that the module reads, or needs to decode the body.
const ANSWERED: [header::HeaderName; 3] =
    [header::CONTENT_TYPE, header::CONTENT_ENCODING, header::ETAG];
/// Small enough that a slow line shows as slow, not as interrupted.
const PIECE: usize = 4096;

const USAGE: &str = "\
Usage: trial-relay <command>

  serve             Answer on http://127.0.0.1:8799/ until stopped.
  first-list        Print the signed list a fresh relay serves.
  status            Say what is served now.

While it runs, in another terminal:
  verified          Answer normally, with a list that names the real key as active.
  withdrawn         Name the key compromised, without a replacement. This is final.
  withdrawn-daemon  Name the key compromised only at the service's key-list URL.
  replaced          Name the key compromised, and go on with a second key.
  nothing           Refuse every request. 'verified' ends that if the key is active.
  slow <kbit/s>     Send slowly from the next file on.
  fast              Send at full speed again.
  reset             Start over with a new list. See README.md.";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Verified,
    Withdrawn,
    Replaced,
}

/// What the relay answers.
#[derive(Deserialize, Serialize)]
struct State {
    stage: Stage,
    /// Sequence of the list served to Model Catalog.
    seq: u64,
    /// The list names the second key. No later list may leave it out.
    has_second_key: bool,
    list: String,
    daemon_list: Option<DaemonList>,
    /// Instead of the real store's head.
    head: Option<String>,
    refuses: bool,
    kbit: Option<u64>,
}

#[derive(Deserialize, Serialize)]
struct DaemonList {
    seq: u64,
    envelope: String,
}

fn state_file() -> Result<PathBuf> {
    if let Some(file) = env::var_os("TRIAL_RELAY_STATE") {
        return Ok(file.into());
    }
    let home = env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(".local/state/ck-trial-relay.json"))
}

impl State {
    fn first(seq: u64) -> Result<Self> {
        Ok(Self {
            stage: Stage::Verified,
            seq,
            has_second_key: false,
            list: sign_list(seq, json!({"state": "active"}), None)?,
            daemon_list: None,
            head: None,
            refuses: false,
            kbit: None,
        })
    }

    fn load() -> Result<Self> {
        match fs::read(state_file()?) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::first(1),
            Err(error) => Err(error.into()),
        }
    }

    fn save(&self) -> Result<()> {
        let file = state_file()?;
        if let Some(folder) = file.parent() {
            fs::create_dir_all(folder)?;
        }
        let new = file.with_extension("new");
        fs::write(&new, serde_json::to_vec_pretty(self)?)?;
        Ok(fs::rename(new, file)?)
    }

    fn list_at(&self, path: &str) -> Option<&str> {
        match path {
            KEY_LIST => Some(&self.list),
            trial::DAEMON_KEY_LIST_PATH => Some(
                self.daemon_list
                    .as_ref()
                    .map_or(&self.list, |list| &list.envelope),
            ),
            _ => None,
        }
    }

    fn next_seq(&self) -> Result<u64> {
        // A shared list must advance past both paths, even after a reset.
        self.daemon_list
            .as_ref()
            .map_or(self.seq, |list| self.seq.max(list.seq))
            .checked_add(1)
            .ok_or_else(|| "the key-list sequence is exhausted".into())
    }

    fn withdraw(&mut self) -> Result<()> {
        self.seq = self.next_seq()?;
        self.stage = Stage::Withdrawn;
        self.head = None;
        let second = self.has_second_key.then_some("compromised");
        self.list = sign_list(self.seq, json!({"state": "compromised"}), second)?;
        self.daemon_list = None;
        Ok(())
    }

    fn withdraw_daemon(&mut self) -> Result<()> {
        if self.stage != Stage::Verified || self.refuses {
            return Err("daemon-only withdrawal needs the relay to be serving 'verified'".into());
        }
        if self.daemon_list.is_none() {
            let seq = self.next_seq()?;
            let envelope = sign_list(seq, json!({"state": "compromised"}), None)?;
            self.daemon_list = Some(DaemonList { seq, envelope });
        }
        Ok(())
    }

    /// As after a real theft: the newest daily snapshot is the last thing that the old
    /// key counts for, and the new key names that release as the head.
    async fn replace(&mut self) -> Result<u64> {
        #[derive(Deserialize)]
        struct Snapshot<'a> {
            envelope: ReleaseEnvelope,
            #[serde(borrow)]
            history_attestation: &'a RawValue,
        }
        let client = client()?;
        let fetch = async |path: &str| -> Result<Vec<u8>> {
            let reply = client.get(real_store()?.join(path)?).send().await?;
            Ok(reply.error_for_status()?.bytes().await?.to_vec())
        };
        let real: Head = serde_json::from_slice(&fetch(HEAD).await?)?;
        let cutoff = real.head.latest_snapshot;
        let bytes = fetch(&format!("/v1/snapshots/{cutoff}")).await?;
        let snapshot: Snapshot<'_> = serde_json::from_slice(&bytes)?;
        let envelope = snapshot.envelope;
        let head = HeadBody {
            release: NonZeroU64::new(cutoff).ok_or("the store has no snapshot yet")?,
            latest_snapshot: cutoff,
            state_hash: envelope.state_hash,
            published_at_ms: envelope.published_at_ms,
        };
        let key = SigningKey::from_bytes(TRIAL_KEY_SEED);
        let signatures =
            sign_head(&head, TRIAL_KEY_ID, &key).map_err(|error| format!("{error:?}"))?;

        self.seq = self.next_seq()?;
        self.stage = Stage::Replaced;
        self.has_second_key = true;
        self.head = Some(serde_json::to_string(&Head { head, signatures })?);
        let cutoff_entry = json!({"release": cutoff, "state_hash": envelope.state_hash,
            "snapshot_sha256": sha256(&bytes),
            "history_sha256": sha256(snapshot.history_attestation.get().as_bytes())});
        self.list = sign_list(
            self.seq,
            json!({"state": "compromised", "cutoff": cutoff_entry}),
            Some("active"),
        )?;
        self.daemon_list = None;
        Ok(cutoff)
    }

    fn describe(&self) -> String {
        let keys = match self.stage {
            Stage::Verified => "models-1 is active",
            Stage::Withdrawn => "models-1 is compromised, and nothing replaces it",
            Stage::Replaced => "models-1 is compromised, and a second key replaces it",
        };
        let speed = self
            .kbit
            .map_or_else(String::new, |kbit| format!("; at most {kbit} kbit/s"));
        let refuses = if self.refuses {
            "Refusing every request ('trial-relay verified', 'withdrawn' or 'replaced' ends that). "
        } else {
            ""
        };
        let daemon = self.daemon_list.as_ref().map_or_else(String::new, |list| {
            format!(
                " The service gets list {}: models-1 is compromised.",
                list.seq
            )
        });
        format!("{refuses}List {}: {keys}{speed}.{daemon}", self.seq)
    }
}

fn published_other_keys() -> Result<Vec<Value>> {
    #[derive(Deserialize)]
    struct Envelope {
        document: String,
    }
    #[derive(Deserialize)]
    struct Document {
        keys: Vec<Value>,
    }

    // Keep the service's other trust keys unchanged from the bundled published list.
    let envelope: Envelope = serde_json::from_str(include_str!("../../cortexkit-keys-1.json"))?;
    let Document { mut keys } = serde_json::from_str(&envelope.document)?;
    keys.retain(|entry| entry["purpose"] != "models-release");
    Ok(keys)
}

/// A compromised `real` key can name the last release for which its signature counts.
fn sign_list(seq: u64, real: Value, second: Option<&str>) -> Result<String> {
    let Source { url, keys, .. } = Source::default();
    let (_, pinned) = validate_store(&url, &keys)?;
    let mut keys = published_other_keys()?;
    for (id, key) in &pinned {
        let mut entry = json!({"purpose": "models-release", "key_id": id,
            "public_key": hex(key.as_bytes())});
        for (name, value) in real.as_object().into_iter().flatten() {
            entry[name] = value.clone();
        }
        keys.push(entry);
    }
    if let Some(state) = second {
        let key = SigningKey::from_bytes(TRIAL_KEY_SEED).verifying_key();
        keys.push(json!({"purpose": "models-release", "key_id": TRIAL_KEY_ID,
            "public_key": hex(key.as_bytes()), "state": state}));
    }
    let document = json!({"format": "cortexkit-keys/v1", "seq": seq,
        "issued_at": "2026-12-25T00:00:00Z", "keys": keys})
    .to_string();
    let root = SigningKey::from_bytes(TRIAL_ROOT_SEED);
    let signature = root.sign(&issuer::signing_input(document.as_bytes()));
    Ok(json!({"document": document, "key_id": trial::ROOT_ID,
        "signature": hex(&signature.to_bytes())})
    .to_string())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn real_store() -> Result<Url> {
    Ok(Url::parse(&Source::default().url)?)
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .use_preconfigured_tls(catalog_tls_config())
        .user_agent(concat!("ck-trial-relay/", env!("CARGO_PKG_VERSION")))
        // Compressed files are handed on as they are.
        .no_gzip()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .build()?)
}

struct Relay {
    client: reqwest::Client,
    /// When the slow line is free again. All requests share it.
    line: Mutex<Instant>,
}

impl Relay {
    async fn pace(&self, bytes: usize, kbit: Option<u64>) {
        let Some(kbit) = kbit else { return };
        let mut free = self.line.lock().await;
        let from = (*free).max(Instant::now());
        *free = from + Duration::from_micros(bytes as u64 * 8 * 1000 / kbit.max(1));
        tokio::time::sleep_until((*free).into()).await;
    }

    async fn answer(&self, stream: TcpStream) -> Result<()> {
        let (input, mut out) = stream.into_split();
        let mut lines = BufReader::new(input.take(64 * 1024)).lines();
        let request = lines.next_line().await?.unwrap_or_default();
        let mut words = request.split_whitespace();
        let (method, path) = (
            words.next().unwrap_or_default().to_owned(),
            words.next().unwrap_or_default().to_owned(),
        );
        let mut asked = HashMap::new();
        while let Some(line) = lines.next_line().await?.filter(|line| !line.is_empty()) {
            if let Some((name, value)) = line.split_once(':') {
                asked.insert(name.to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let state = State::load()?;
        let status = if state.refuses {
            reply(&mut out, StatusCode::SERVICE_UNAVAILABLE, "", b"").await?
        } else if method != "GET" {
            reply(&mut out, StatusCode::METHOD_NOT_ALLOWED, "", b"").await?
        } else if let Some(list) = state.list_at(&path) {
            let tag = format!("\"{}\"", sha256(list.as_bytes()));
            let headers = format!("ETag: {tag}\r\n");
            if asked.get("if-none-match") == Some(&tag) {
                reply(&mut out, StatusCode::NOT_MODIFIED, &headers, b"").await?
            } else {
                reply(&mut out, StatusCode::OK, &headers, list.as_bytes()).await?
            }
        } else if let Some(head) = state.head.as_ref().filter(|_| path == HEAD) {
            reply(&mut out, StatusCode::OK, "", head.as_bytes()).await?
        } else if path.starts_with("/v1/") {
            self.pass(&mut out, &path, &asked, state.kbit).await?
        } else {
            reply(&mut out, StatusCode::NOT_FOUND, "", b"").await?
        };
        println!("{path} {}", status.as_u16());
        Ok(())
    }

    /// Hand on the real store's answer.
    async fn pass(
        &self,
        out: &mut OwnedWriteHalf,
        path: &str,
        asked: &HashMap<String, String>,
        kbit: Option<u64>,
    ) -> Result<StatusCode> {
        let mut request = self.client.get(real_store()?.join(path)?);
        for name in ASKED {
            if let Some(value) = asked.get(name.as_str()) {
                request = request.header(name, value);
            }
        }
        let mut answer = match request.send().await {
            Ok(answer) => answer,
            Err(error) => {
                eprintln!("{path}: the real store does not answer: {error:?}");
                return reply(out, StatusCode::BAD_GATEWAY, "", b"").await;
            }
        };
        let status = answer.status();
        if status == StatusCode::NOT_MODIFIED {
            return reply(out, status, "", b"").await;
        }
        let mut headers = format!("HTTP/1.1 {status}\r\n");
        for name in ANSWERED {
            if let Some(value) = answer.headers().get(&name) {
                headers += &format!("{name}: {}\r\n", value.to_str()?);
            }
        }
        headers += "Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        out.write_all(headers.as_bytes()).await?;
        // An error on the way leaves out the last piece, so the module sees that the
        // file is not complete.
        while let Some(chunk) = answer.chunk().await? {
            for piece in chunk.chunks(PIECE) {
                self.pace(piece.len(), kbit).await;
                let size = format!("{:x}\r\n", piece.len());
                out.write_all(&[size.as_bytes(), piece, b"\r\n"].concat())
                    .await?;
            }
        }
        out.write_all(b"0\r\n\r\n").await?;
        Ok(status)
    }
}

async fn reply(
    out: &mut OwnedWriteHalf,
    status: StatusCode,
    headers: &str,
    body: &[u8],
) -> Result<StatusCode> {
    let length = body.len();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {length}\r\n{headers}Connection: close\r\n\r\n"
    );
    out.write_all(head.as_bytes()).await?;
    out.write_all(body).await?;
    Ok(status)
}

async fn serve() -> Result<()> {
    let address = Url::parse(trial::STORE_URL)?;
    let address = address.socket_addrs(|| None)?;
    let listener = TcpListener::bind(&address[..]).await?;
    let relay = Arc::new(Relay {
        client: client()?,
        line: Mutex::new(Instant::now()),
    });
    let state = State::load()?;
    state.save()?;
    println!(
        "Serving {} from {}\n{}",
        trial::STORE_URL,
        real_store()?,
        state.describe()
    );
    loop {
        let (stream, _) = listener.accept().await?;
        let relay = Arc::clone(&relay);
        tokio::spawn(async move {
            if let Err(error) = relay.answer(stream).await {
                eprintln!("a request ended early: {error}");
            }
        });
    }
}

async fn run(args: &[&str]) -> Result<()> {
    let mut state = match args {
        ["serve"] => return serve().await,
        ["first-list"] => {
            io::stdout().write_all(State::first(1)?.list.as_bytes())?;
            return Ok(());
        }
        ["help" | "--help" | "-h"] => {
            println!("{USAGE}");
            return Ok(());
        }
        _ => State::load()?,
    };
    match (args, state.stage) {
        (["status"], _) => {}
        (["nothing"], _) => state.refuses = true,
        (["withdrawn-daemon"], _) => state.withdraw_daemon()?,
        (["slow", kbit], _) => {
            let kbit = kbit.parse().ok().filter(|kbit| *kbit > 0);
            state.kbit = Some(kbit.ok_or("slow needs a number of kbit/s above 0")?);
        }
        (["fast"], _) => state.kbit = None,
        (["reset"], _) => {
            state = State {
                kbit: state.kbit,
                ..State::first(state.next_seq()?)?
            };
        }
        (["verified"], Stage::Verified) if state.daemon_list.is_some() => {
            return Err("the service's key list names the key compromised. Run 'trial-relay reset' and follow \"Start over\" in README.md".into());
        }
        (["verified"], Stage::Verified)
        | (["withdrawn"], Stage::Withdrawn)
        | (["replaced"], Stage::Replaced) => state.refuses = false,
        (["withdrawn"], _) => {
            state.withdraw()?;
            state.refuses = false;
        }
        (["replaced"], Stage::Verified) => {
            let cutoff = state.replace().await?;
            state.refuses = false;
            println!("The old key counts up to release {cutoff}. The second key names that release as the newest one.");
        }
        (["replaced"], Stage::Withdrawn) => {
            return Err("the withdrawal is final: a key that was closed without a cutoff can never get one. Run 'trial-relay reset' and follow \"Start over\" in README.md".into());
        }
        (["verified"], _) => {
            return Err("a compromised key never becomes active again. Run 'trial-relay reset' and follow \"Start over\" in README.md".into());
        }
        _ => return Err(USAGE.into()),
    }
    if args != ["status"] {
        state.save()?;
    }
    println!("{}", state.describe());
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match run(&args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("trial-relay: {error}");
            ExitCode::FAILURE
        }
    }
}
