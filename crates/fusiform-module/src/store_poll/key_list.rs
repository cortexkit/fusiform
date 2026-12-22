use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use cortexkit_trust::{
    check_successor, verify, FileStore, KeyListState, TrustError, TrustRoot, VerifiedKeyList,
};
use fusiform_release::sha256;
use reqwest::{header, Client, StatusCode, Url};

use super::{
    catalog_tls_config, step, ApplyWorker, Download, FileKind, Progress, CONNECT_TIMEOUT,
    READ_TIMEOUT,
};

#[cfg(test)]
pub(super) mod tests;

const PATH: &str = ".well-known/cortexkit-keys.json";
const LABEL: &str = "store signing key list";

type State = KeyListState<FileStore>;

/// What a list from the daemon means next to the ones already known.
#[derive(Clone, Debug)]
pub(super) enum Offer {
    /// The daemon has no list, or only an older one.
    Nothing,
    /// The newest list known here, which may already be saved.
    Newest(Box<VerifiedKeyList>),
    /// The root signed it, but it cannot follow the list already known.
    Contradicts(String),
}

#[derive(Default)]
struct Offered {
    list: Option<VerifiedKeyList>,
    /// The daemon's latest answer still gave this list.
    current: bool,
}

/// The key lists already on this computer: the one saved under this root, the
/// one the build carries, and the newest one the daemon offered. A directory per
/// root keeps a list saved under another root out of reach.
#[derive(Clone)]
pub(super) struct Local {
    root: TrustRoot,
    bundled: Option<Arc<Vec<u8>>>,
    data_dir: PathBuf,
    state: Arc<Mutex<Option<State>>>,
    offered: Arc<Mutex<Offered>>,
}

impl Local {
    fn with_state<T>(
        &self,
        call: impl FnOnce(&mut State) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "store signing key list worker failed")?;
        if state.is_none() {
            *state = Some(open(&self.data_dir, self.root.clone(), &[])?);
        }
        call(state.as_mut().expect("key-list state is open"))
    }

    pub(super) fn root_id(&self) -> &str {
        &self.root.key_id
    }

    fn offered(&self) -> MutexGuard<'_, Offered> {
        self.offered.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The newest list on this computer, and whether it still has to be saved.
    /// A bundled or offered list is judged before it is saved, like a downloaded
    /// one.
    pub(super) fn newest(&self) -> Result<Option<(VerifiedKeyList, bool)>, String> {
        let known = self.saved_or_bundled()?;
        let Some(offered) = self.offered().list.clone() else {
            return Ok(known);
        };
        Ok(match known {
            Some((list, unsaved))
                if list.seq() >= offered.seq() || check_successor(&list, &offered).is_err() =>
            {
                Some((list, unsaved))
            }
            _ => Some((offered, true)),
        })
    }

    /// Verify the daemon's list and compare it with the newest one known.
    /// `None` means that the daemon has no list.
    pub(super) fn offer(&self, envelope: Option<&[u8]>) -> Result<Offer, String> {
        self.withdraw_offer();
        let Some(envelope) = envelope else {
            return Ok(Offer::Nothing);
        };
        let list = step("verify", verify(envelope, &self.root))?;
        if let Some((known, _)) = self.newest()? {
            match check_successor(&known, &list) {
                Ok(()) => (),
                Err(TrustError::OlderList) => return Ok(Offer::Nothing),
                Err(error) => {
                    return Ok(Offer::Contradicts(format!(
                        "the daemon's signing key list {} contradicts list {}: {error}",
                        list.seq(),
                        known.seq()
                    )))
                }
            }
        }
        *self.offered() = Offered {
            list: Some(list.clone()),
            current: true,
        };
        Ok(Offer::Newest(Box::new(list)))
    }

    /// The daemon no longer vouches for its list being the newest. The list
    /// itself stays known, because this computer never goes back to an older one.
    pub(super) fn withdraw_offer(&self) {
        self.offered().current = false;
    }

    fn saved_or_bundled(&self) -> Result<Option<(VerifiedKeyList, bool)>, String> {
        let saved = self.saved()?;
        let Some(bundled) = &self.bundled else {
            return Ok(saved.map(|list| (list, false)));
        };
        let bundled = step("bundled signing key list", verify(bundled, &self.root))?;
        let Some(saved) = saved else {
            return Ok(Some((bundled, true)));
        };
        match check_successor(&saved, &bundled) {
            Ok(()) if saved.seq() < bundled.seq() => Ok(Some((bundled, true))),
            Ok(()) | Err(TrustError::OlderList) => Ok(Some((saved, false))),
            Err(error) => step("bundled signing key list", Err(error)),
        }
    }

    fn saved(&self) -> Result<Option<VerifiedKeyList>, String> {
        self.with_state(|state| {
            step(LABEL, state.reload())?;
            Ok(step(LABEL, state.current())?.cloned())
        })
    }

    /// Verify a downloaded list and that it may follow the saved one. Nothing is
    /// saved: a list that withdraws the catalog must not reach the disk before
    /// the trust file says so.
    fn candidate(&self, envelope: &[u8]) -> Result<VerifiedKeyList, String> {
        let candidate = step(LABEL, verify(envelope, &self.root))?;
        if let Some((known, _)) = self.newest()? {
            match check_successor(&known, &candidate) {
                // The model store may lag behind the daemon.
                Err(TrustError::OlderList) if self.offered().current => return Ok(known),
                checked => step(LABEL, checked)?,
            }
        }
        Ok(candidate)
    }

    /// Save a list that has been judged. Repeating this for the same list is safe.
    pub(super) fn accept(&self, envelope: &[u8]) -> Result<(), String> {
        self.with_state(|state| step(LABEL, state.accept(envelope)).map(drop))
    }
}

pub(super) struct Reader {
    url: Url,
    client: Client,
    local: Local,
}

impl Reader {
    pub(super) fn new(
        url: &Url,
        root: TrustRoot,
        bundled: Option<Vec<u8>>,
        store_path: &Path,
    ) -> Result<Self, String> {
        let data_dir = store_path.parent().ok_or("store has no data directory")?;
        let client = step(
            LABEL,
            Client::builder()
                .use_preconfigured_tls(catalog_tls_config())
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_TIMEOUT)
                // A host that compresses a reply may weaken its ETag, which has
                // to be the digest of the signed bytes.
                .no_gzip()
                .user_agent(concat!("ck-fusiform/", env!("CARGO_PKG_VERSION")))
                .redirect(reqwest::redirect::Policy::none())
                .build(),
        )?;
        Ok(Self {
            url: step(LABEL, url.join(PATH))?,
            client,
            local: Local {
                root,
                bundled: bundled.map(Arc::new),
                data_dir: data_dir.to_owned(),
                state: Arc::default(),
                offered: Arc::default(),
            },
        })
    }

    pub(super) fn local(&self) -> Local {
        self.local.clone()
    }

    pub(super) async fn cached(
        &self,
        worker: &ApplyWorker,
    ) -> Result<Option<VerifiedKeyList>, String> {
        let local = self.local();
        worker
            .run(LABEL, move || Ok(local.newest()?.map(|(list, _)| list)))
            .await
    }

    /// Download and verify the current list without saving a new one.
    pub(super) async fn fetch(
        &self,
        worker: &ApplyWorker,
        progress: &Progress,
    ) -> Result<VerifiedKeyList, String> {
        let prior = self
            .cached(worker)
            .await?
            .map(|list| etag(list.envelope_bytes()));
        let mut request = self.client.get(self.url.clone());
        if let Some(tag) = &prior {
            request = request.header(header::IF_NONE_MATCH, tag);
        }
        let response = Download::send(request, LABEL, FileKind::KeyList).await?;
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
                let local = self.local();
                worker
                    .run(LABEL, move || {
                        // Another writer may have saved a newer list meanwhile.
                        // Saving the list again checks the durable copy itself.
                        local
                            .newest()?
                            .map(|(list, _)| list)
                            .filter(|list| etag(list.envelope_bytes()) == expected)
                            .ok_or_else(|| {
                                format!(
                                    "{LABEL}: HTTP 304 no longer matches the verified local copy"
                                )
                            })
                    })
                    .await
            }
            StatusCode::OK => {
                let bytes = response.bytes(progress).await?;
                let local = self.local();
                worker
                    .run(LABEL, move || {
                        if supplied.as_deref() != Some(&etag(&bytes)) {
                            return Err(format!(
                                "{LABEL}: HTTP 200 without the envelope's strong ETag"
                            ));
                        }
                        local.candidate(&bytes)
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

fn open(data_dir: &Path, root: TrustRoot, bundle: &[&[u8]]) -> Result<State, String> {
    let store = step(
        LABEL,
        FileStore::new(data_dir, root.clone(), Duration::from_secs(1)),
    )?;
    step(LABEL, KeyListState::open(root, store, bundle))
}
