use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use cortexkit_trust::{FileStore, KeyListState, TrustRoot, VerifiedKeyList, MAX_ENVELOPE_BYTES};
use fusiform_release::sha256;
use reqwest::{header, Client, StatusCode, Url};

use super::{catalog_tls_config, step, ApplyWorker};

#[cfg(test)]
pub(super) mod tests;

const PATH: &str = ".well-known/cortexkit-keys.json";
const LABEL: &str = "store signing key list";

type State = KeyListState<FileStore>;

pub(super) struct Reader {
    url: Url,
    client: Client,
    root: TrustRoot,
    data_dir: PathBuf,
    state: Arc<Mutex<Option<State>>>,
}

impl Reader {
    pub(super) fn new(url: &Url, root: TrustRoot, store_path: &Path) -> Result<Self, String> {
        let data_dir = store_path.parent().ok_or("store has no data directory")?;
        let client = step(
            LABEL,
            Client::builder()
                .use_preconfigured_tls(catalog_tls_config())
                .timeout(Duration::from_secs(90))
                .user_agent(concat!("ck-fusiform/", env!("CARGO_PKG_VERSION")))
                .redirect(reqwest::redirect::Policy::none())
                .build(),
        )?;
        Ok(Self {
            url: step(LABEL, url.join(PATH))?,
            client,
            root,
            data_dir: data_dir.to_owned(),
            state: Arc::default(),
        })
    }

    async fn with_state<T: Send + 'static>(
        &self,
        worker: &ApplyWorker,
        call: impl FnOnce(&mut State) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let root = self.root.clone();
        let data_dir = self.data_dir.clone();
        let state = Arc::clone(&self.state);
        worker
            .run(LABEL, move || {
                let mut state = state
                    .lock()
                    .map_err(|_| "store signing key list worker failed")?;
                if state.is_none() {
                    *state = Some(open(&data_dir, root, &[])?);
                }
                call(state.as_mut().expect("key-list state is open"))
            })
            .await
    }

    pub(super) async fn cached(
        &self,
        worker: &ApplyWorker,
    ) -> Result<Option<VerifiedKeyList>, String> {
        self.with_state(worker, |state| {
            step(LABEL, state.reload())?;
            Ok(step(LABEL, state.current())?.cloned())
        })
        .await
    }

    pub(super) async fn refresh(&self, worker: &ApplyWorker) -> Result<VerifiedKeyList, String> {
        let prior = self
            .cached(worker)
            .await?
            .map(|list| etag(list.envelope_bytes()));
        let mut request = self.client.get(self.url.clone());
        if let Some(tag) = &prior {
            request = request.header(header::IF_NONE_MATCH, tag);
        }
        let mut response = step(LABEL, request.send().await)?;
        let supplied = {
            let mut tags = response.headers().get_all(header::ETAG).iter();
            let first = tags.next();
            first
                .filter(|_| tags.next().is_none())
                .and_then(|tag| tag.to_str().ok())
                .map(str::to_owned)
        };
        match response.status() {
            StatusCode::NOT_MODIFIED => {
                let expected = prior
                    .filter(|prior| Some(prior) == supplied.as_ref())
                    .ok_or_else(|| format!("{LABEL}: HTTP 304 without a matching verified ETag"))?;
                self.with_state(worker, move |state| {
                    let bytes = current(state)?.envelope_bytes().to_vec();
                    // Even an idempotent accept checks the actual durable record and
                    // refuses a stale 304 if another writer committed a newer list.
                    step(LABEL, state.accept(&bytes))?;
                    let list = current(state)?;
                    if etag(list.envelope_bytes()) != expected {
                        return Err(format!(
                            "{LABEL}: HTTP 304 no longer matches the verified local copy"
                        ));
                    }
                    Ok(list.clone())
                })
                .await
            }
            StatusCode::OK => {
                let mut bytes = Vec::new();
                while let Some(chunk) = step(LABEL, response.chunk().await)? {
                    if chunk.len() > MAX_ENVELOPE_BYTES - bytes.len() {
                        return Err(format!("{LABEL}: envelope_too_large"));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                self.with_state(worker, move |state| {
                    if supplied.as_deref() != Some(&etag(&bytes)) {
                        return Err(format!(
                            "{LABEL}: HTTP 200 without the envelope's strong ETag"
                        ));
                    }
                    step(LABEL, state.accept(&bytes))?;
                    Ok(current(state)?.clone())
                })
                .await
            }
            status => Err(format!("{LABEL}: HTTP {status}")),
        }
    }
}

fn etag(bytes: &[u8]) -> String {
    format!("\"{}\"", sha256(bytes))
}

fn current(state: &State) -> Result<&VerifiedKeyList, String> {
    step(LABEL, state.current())?.ok_or_else(|| format!("{LABEL}: no verified list"))
}

fn open(data_dir: &Path, root: TrustRoot, bundle: &[&[u8]]) -> Result<State, String> {
    let store = step(
        LABEL,
        FileStore::new(data_dir, root.clone(), Duration::from_secs(1)),
    )?;
    step(LABEL, KeyListState::open(root, store, bundle))
}
