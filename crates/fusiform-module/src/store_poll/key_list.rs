use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use cortexkit_trust::{check_successor, verify, TrustError, TrustRoot, VerifiedKeyList};
use fusiform_release::sha256;
use reqwest::{header, Client, StatusCode, Url};
use serde::{Deserialize, Serialize};

use super::{
    catalog_tls_config, step, ApplyWorker, Download, FileKind, Progress, CONNECT_TIMEOUT,
    READ_TIMEOUT,
};
use crate::files;

#[cfg(test)]
pub(super) mod tests;

const PATH: &str = ".well-known/cortexkit-keys.json";
const LABEL: &str = "store signing key list";
const FILE: &str = "signing-key-list.json";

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

/// What a verified list is next to the ones known.
enum Taken {
    Newest(VerifiedKeyList),
    /// Older than this known one.
    Older(VerifiedKeyList),
    Contradicts(String),
}

/// The signed text of the newest list. A list of another root grants nothing.
#[derive(Deserialize, Serialize)]
struct Saved {
    root_id: String,
    list: String,
    /// Another signed list with the same sequence. The next one has to follow
    /// both, whichever of the two was seen first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rival: Option<String>,
}

#[derive(Default)]
struct Session {
    /// The newest list that the daemon or the model store gave this process.
    fetched: Option<VerifiedKeyList>,
    rival: Option<VerifiedKeyList>,
    /// The daemon's latest answer still gave the newest list.
    vouched: bool,
}

/// The key lists already on this computer: the saved one, the one the build
/// carries, and the newest one that was fetched.
#[derive(Clone)]
pub(super) struct Local {
    root: TrustRoot,
    bundled: Option<Arc<Vec<u8>>>,
    path: PathBuf,
    session: Arc<Mutex<Session>>,
}

pub(super) struct Newest {
    pub(super) list: VerifiedKeyList,
    pub(super) saved: bool,
    /// The daemon or the model store gave a list to this process.
    pub(super) fetched: bool,
}

impl Local {
    pub(super) fn root_id(&self) -> &str {
        &self.root.key_id
    }

    fn session(&self) -> MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn verify(&self, envelope: &[u8]) -> Result<VerifiedKeyList, String> {
        step(LABEL, verify(envelope, &self.root))
    }

    /// The saved list and its rival.
    fn saved(&self) -> Result<Option<(VerifiedKeyList, Option<VerifiedKeyList>)>, String> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return step(LABEL, Err(error)),
        };
        let damaged = |why: String| format!("the saved signing key list is damaged: {why}");
        let saved: Saved =
            serde_json::from_slice(&bytes).map_err(|error| damaged(error.to_string()))?;
        if saved.root_id != self.root.key_id {
            return Ok(None);
        }
        let read = |text: &str| self.verify(text.as_bytes()).map_err(damaged);
        Ok(Some((
            read(&saved.list)?,
            saved.rival.as_deref().map(read).transpose()?,
        )))
    }

    /// The newest list on this computer. A bundled or fetched list is judged
    /// before it is saved. In place of a damaged one, only a fetched list counts,
    /// because the bundled one may be older.
    pub(super) fn newest(&self) -> Result<Option<Newest>, String> {
        let fetched = self.session().fetched.clone();
        let was_fetched = fetched.is_some();
        let (saved, bundled) = match self.saved() {
            Ok(saved) => (saved, self.bundled.as_ref()),
            Err(error) if fetched.is_none() => return Err(error),
            Err(_) => (None, None),
        };
        let mut newest = saved.map(|(list, _)| (list, true));
        let bundled = bundled
            .map(|bundled| step("bundled signing key list", verify(bundled, &self.root)))
            .transpose()?;
        if let Some(bundled) = bundled {
            let follows = newest
                .as_ref()
                .map_or(Ok(()), |(known, _)| check_successor(known, &bundled));
            match follows {
                Ok(())
                    if newest
                        .as_ref()
                        .is_some_and(|(known, _)| known.seq() == bundled.seq()) => {}
                Ok(()) => newest = Some((bundled, false)),
                Err(TrustError::OlderList) => {}
                Err(error) => return step("bundled signing key list", Err(error)),
            }
        }
        if let Some(fetched) = fetched {
            let newer = newest.as_ref().is_none_or(|(known, _)| {
                known.seq() < fetched.seq() && check_successor(known, &fetched).is_ok()
            });
            if newer {
                newest = Some((fetched, false));
            }
        }
        Ok(newest.map(|(list, saved)| Newest {
            list,
            saved,
            fetched: was_fetched,
        }))
    }

    /// Another list with the same sequence as the newest one.
    fn rival(&self, newest: &VerifiedKeyList) -> Option<VerifiedKeyList> {
        let saved = self.saved().ok().flatten().and_then(|(_, rival)| rival);
        [self.session().rival.clone(), saved]
            .into_iter()
            .flatten()
            .find(|rival| {
                rival.seq() == newest.seq() && rival.document_digest() != newest.document_digest()
            })
    }

    /// Why new data has to wait, although the newest list stays in force.
    pub(super) fn contradiction(&self) -> Option<String> {
        let newest = self.newest().ok()??.list;
        self.rival(&newest).map(|rival| {
            format!(
                "{LABEL}: two signed lists have sequence {}, {} and {}: {}; waiting for the next one",
                newest.seq(),
                newest.document_digest_hex(),
                rival.document_digest_hex(),
                TrustError::ConflictingList,
            )
        })
    }

    /// Verify a list from the daemon or the model store and take it for the
    /// newest if it follows the ones known. Nothing is saved: a list that
    /// withdraws the catalog must not reach the disk before the trust file says so.
    fn take(&self, envelope: &[u8]) -> Result<Taken, String> {
        let list = self.verify(envelope)?;
        let known = self.newest().ok().flatten().map(|newest| newest.list);
        if let Some(known) = known {
            match check_successor(&known, &list) {
                Ok(()) => {}
                Err(TrustError::OlderList) => return Ok(Taken::Older(known)),
                Err(TrustError::ConflictingList) => {
                    self.session().rival = Some(list);
                    // The conflict is saved before anything else happens. Until
                    // that works, every poll that meets it again tries it again.
                    if self.saved().is_ok_and(|saved| {
                        saved.is_some_and(|(saved, _)| saved.seq() == known.seq())
                    }) {
                        self.save(&known)?;
                    }
                    return Ok(Taken::Contradicts(self.contradiction().unwrap_or_else(
                        || format!("{LABEL}: {}", TrustError::ConflictingList),
                    )));
                }
                Err(error) => {
                    return Ok(Taken::Contradicts(format!(
                        "{LABEL}: list {} contradicts list {}: {error}",
                        list.seq(),
                        known.seq()
                    )))
                }
            }
            if let Some(rival) = self.rival(&known).filter(|_| list.seq() > known.seq()) {
                if let Err(error) = check_successor(&rival, &list) {
                    return Ok(Taken::Contradicts(format!(
                        "{LABEL}: list {} contradicts one of the two lists {}: {error}",
                        list.seq(),
                        rival.seq()
                    )));
                }
            }
        }
        self.session().fetched = Some(list.clone());
        Ok(Taken::Newest(list))
    }

    /// `None` means that the daemon has no list.
    pub(super) fn offer(&self, envelope: Option<&[u8]>) -> Result<Offer, String> {
        self.withdraw_offer();
        let Some(envelope) = envelope else {
            return Ok(Offer::Nothing);
        };
        Ok(match self.take(envelope)? {
            Taken::Newest(list) => {
                self.session().vouched = true;
                Offer::Newest(Box::new(list))
            }
            Taken::Older(_) => Offer::Nothing,
            Taken::Contradicts(why) => Offer::Contradicts(why),
        })
    }

    /// The daemon no longer vouches for its list being the newest. The list
    /// itself stays known, because this computer never goes back to an older one.
    pub(super) fn withdraw_offer(&self) {
        self.session().vouched = false;
    }

    fn candidate(&self, envelope: &[u8]) -> Result<VerifiedKeyList, String> {
        match self.take(envelope)? {
            Taken::Newest(list) => Ok(list),
            // The model store may lag behind the daemon.
            Taken::Older(known) if self.session().vouched => Ok(known),
            Taken::Older(_) => step(LABEL, Err(TrustError::OlderList)),
            Taken::Contradicts(why) => Err(why),
        }
    }

    /// Save a list that has been judged. Repeating this for the same list also
    /// repairs a damaged file.
    pub(super) fn save(&self, list: &VerifiedKeyList) -> Result<(), String> {
        let rival = self.rival(list);
        let digest = |list: &VerifiedKeyList| *list.document_digest();
        if let Ok(Some((saved, saved_rival))) = self.saved() {
            if saved.seq() > list.seq() {
                return step(LABEL, Err(TrustError::OlderList));
            }
            if digest(&saved) == digest(list)
                && saved_rival.as_ref().map(digest) == rival.as_ref().map(digest)
            {
                return Ok(());
            }
        }
        let text = |list: &VerifiedKeyList| {
            String::from_utf8(list.envelope_bytes().to_vec()).expect("a verified list is UTF-8")
        };
        let saved = Saved {
            root_id: self.root.key_id.clone(),
            list: text(list),
            rival: rival.as_ref().map(text),
        };
        step(LABEL, files::replace_json(&self.path, &saved))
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
                path: store_path.with_file_name(FILE),
                session: Arc::default(),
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
            .run(LABEL, move || Ok(local.newest()?.map(|newest| newest.list)))
            .await
    }

    /// Download and verify the current list without saving a new one.
    pub(super) async fn fetch(
        &self,
        worker: &ApplyWorker,
        progress: &Progress,
    ) -> Result<VerifiedKeyList, String> {
        // A fetched list can repair a damaged one.
        let prior = self
            .cached(worker)
            .await
            .unwrap_or_default()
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
                        let known = local
                            .newest()?
                            .map(|newest| newest.list)
                            .filter(|list| etag(list.envelope_bytes()) == expected)
                            .ok_or_else(|| {
                                format!(
                                    "{LABEL}: HTTP 304 no longer matches the verified local copy"
                                )
                            })?;
                        local.session().fetched = Some(known.clone());
                        Ok(known)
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
