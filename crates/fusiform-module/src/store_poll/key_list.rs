//! The signing key lists this computer knows, and the one published by the model
//! store. Which of them is in force is decided in `fleet.rs`.

use cortexkit_trust::{check_successor, verify, TrustError, TrustRoot, VerifiedKeyList};
use fusiform_release::sha256;
use reqwest::{header, Client, StatusCode, Url};

use super::{
    catalog_tls_config, step, ApplyWorker, Download, FileKind, Progress, CONNECT_TIMEOUT,
    READ_TIMEOUT,
};
use crate::catalog_trust::KeyState;

#[cfg(test)]
pub(super) mod tests;

const PATH: &str = ".well-known/cortexkit-keys.json";
const LABEL: &str = "store signing key list";

/// What a verified list is next to the ones known.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Taken {
    /// It is the newest one now, or was already.
    Newest,
    /// A newer one is known.
    Older,
    /// The root signed it, but it cannot follow a list that is known.
    Contradicts(String),
}

pub(super) struct Lists {
    root: TrustRoot,
    bundled: Option<Vec<u8>>,
    newest: Option<VerifiedKeyList>,
    /// Another signed list with the sequence of the newest one. The next one has to
    /// follow both, whichever of the two was seen first.
    rival: Option<VerifiedKeyList>,
}

impl Lists {
    pub(super) fn new(root: TrustRoot, bundled: Option<Vec<u8>>) -> Self {
        Self {
            root,
            bundled,
            newest: None,
            rival: None,
        }
    }

    pub(super) fn root_id(&self) -> &str {
        &self.root.key_id
    }

    /// Start with the saved lists and the one this build carries. A damaged copy
    /// counts as none. The sequences that the caller compares show what is missing.
    pub(super) fn load(&mut self, saved: &KeyState) {
        let read = |list: &Option<String>| {
            let list = list
                .as_ref()
                .filter(|_| saved.root_id == self.root.key_id)?;
            let list = verify(list.as_bytes(), &self.root);
            list.inspect_err(|error| tracing::warn!(error = %error, "the saved signing key list"))
                .ok()
        };
        self.newest = read(&saved.list);
        self.rival = read(&saved.rival);
        if let Some(bundled) = self.bundled.take() {
            match self.take(&bundled) {
                Ok(Taken::Contradicts(why)) | Err(why) => {
                    tracing::warn!(why = %why, "the bundled signing key list");
                }
                Ok(_) => {}
            }
        }
    }

    pub(super) fn newest(&self) -> Option<&VerifiedKeyList> {
        self.newest.as_ref()
    }

    /// Verify a list from any source and take it for the newest if it follows the
    /// ones known.
    pub(super) fn take(&mut self, envelope: &[u8]) -> Result<Taken, String> {
        let list = step(LABEL, verify(envelope, &self.root))?;
        let known = [self.newest.clone(), self.rival.clone()];
        for known in known.iter().flatten() {
            if known.document_digest() == list.document_digest() {
                return Ok(Taken::Newest);
            }
        }
        for known in known.iter().flatten() {
            match check_successor(known, &list) {
                Ok(()) => {}
                Err(TrustError::OlderList) => return Ok(Taken::Older),
                Err(error) => {
                    let why = format!(
                        "{LABEL}: list {} ({}) contradicts list {} ({}): {error}",
                        list.seq(),
                        list.document_digest_hex(),
                        known.seq(),
                        known.document_digest_hex(),
                    );
                    if error == TrustError::ConflictingList {
                        self.rival = Some(list);
                    }
                    return Ok(Taken::Contradicts(why));
                }
            }
        }
        self.newest = Some(list);
        self.rival = None;
        Ok(Taken::Newest)
    }

    /// Why new data has to wait, although the newest list stays in force.
    pub(super) fn contradiction(&self) -> Option<String> {
        let (newest, rival) = self.newest.as_ref().zip(self.rival.as_ref())?;
        Some(format!(
            "{LABEL}: two signed lists have sequence {}, {} and {}: {}; waiting for the next one",
            newest.seq(),
            newest.document_digest_hex(),
            rival.document_digest_hex(),
            TrustError::ConflictingList,
        ))
    }

    /// What to save of them.
    pub(super) fn state(&self) -> KeyState {
        let text = |list: &VerifiedKeyList| {
            String::from_utf8(list.envelope_bytes().to_vec()).expect("a verified list is UTF-8")
        };
        KeyState {
            root_id: self.root.key_id.clone(),
            list_seq: self.newest.as_ref().map_or(0, VerifiedKeyList::seq),
            list: self.newest.as_ref().map(text),
            rival: self.rival.as_ref().map(text),
            refuted: Vec::new(),
        }
    }
}

/// Reads the list that the model store publishes.
pub(super) struct Reader {
    url: Url,
    client: Client,
}

impl Reader {
    pub(super) fn new(url: &Url) -> Result<Self, String> {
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
        })
    }

    /// Download the current list and take it. Says whether the store sent the
    /// newest one known, or an older one.
    pub(super) async fn fetch(
        &self,
        lists: &mut Lists,
        worker: &ApplyWorker,
        progress: &Progress,
    ) -> Result<Taken, String> {
        let prior = lists.newest().map(|list| etag(list.envelope_bytes()));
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
            StatusCode::NOT_MODIFIED if prior.is_some() && prior == supplied => Ok(Taken::Newest),
            StatusCode::NOT_MODIFIED => Err(format!(
                "{LABEL}: HTTP 304 without a matching verified ETag"
            )),
            StatusCode::OK => {
                let bytes = response.bytes(progress).await?;
                let bytes = worker
                    .run(LABEL, move || {
                        if supplied.as_deref() == Some(&etag(&bytes)) {
                            Ok(bytes)
                        } else {
                            Err(format!(
                                "{LABEL}: HTTP 200 without the envelope's strong ETag"
                            ))
                        }
                    })
                    .await?;
                lists.take(&bytes)
            }
            status => Err(format!("{LABEL}: HTTP {status}")),
        }
    }
}

fn etag(bytes: &[u8]) -> String {
    format!("\"{}\"", sha256(bytes))
}
