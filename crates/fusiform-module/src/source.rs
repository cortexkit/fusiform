use std::{collections::BTreeMap, path::Path};

use cortexkit_trust::TrustRoot;
use fusiform_release::{decode_release_public_key, VerifyingKey};
use reqwest::Url;

use crate::store_poll::StorePoller;

// The root that signs CortexKit's lists of signing keys, and the first list. The
// list lets a computer check the catalog before it has fetched a newer one.
const PRODUCTION_ROOT_ID: &str = "fleet-root-1";
const PRODUCTION_ROOT_PUBLIC_KEY: [u8; 32] = [
    0xb5, 0x5b, 0xb5, 0x10, 0xe0, 0xe1, 0xb5, 0x1d, 0xd5, 0xd2, 0x8d, 0x1e, 0x0d, 0x9b, 0x27, 0x70,
    0xd5, 0x9b, 0x35, 0xda, 0xea, 0x64, 0x1f, 0xb5, 0x2e, 0x3c, 0xd9, 0x0c, 0xb3, 0x97, 0x42, 0xdb,
];
const PRODUCTION_KEY_LIST: &[u8] = include_bytes!("../cortexkit-keys-1.json");

// Production signed catalog store, and the release key that the first list names.
const PRODUCTION_STORE_URL: &str = "https://models.cortexkit.io/";
const PRODUCTION_KEY_ID: &str = "models-1";
const PRODUCTION_PUBLIC_KEY: &str = "YMEG61WYx6n19Xs44Q6FlEmsbEee_gvDnpl7GOjwz2U";

#[derive(Clone)]
pub struct Source {
    pub url: String,
    pub keys: Vec<PinnedKey>,
    trust_root: Option<(TrustRoot, Option<Vec<u8>>)>,
    pinned_start: Option<PinnedKey>,
}

impl Default for Source {
    fn default() -> Self {
        Self::new(
            PRODUCTION_STORE_URL.into(),
            vec![PinnedKey::new(
                PRODUCTION_KEY_ID.into(),
                PRODUCTION_PUBLIC_KEY.into(),
            )],
        )
    }
}

impl Source {
    pub fn new(url: String, keys: Vec<PinnedKey>) -> Self {
        Self {
            url,
            keys,
            trust_root: None,
            pinned_start: None,
        }
    }

    /// Trust the model keys in lists signed by `root`. A build that changes the
    /// root also carries the first list signed by it, because lists saved under
    /// the previous root grant nothing.
    pub fn with_trust_root(url: String, root: TrustRoot, bundled_list: Option<Vec<u8>>) -> Self {
        Self {
            url,
            keys: Vec::new(),
            trust_root: Some((root, bundled_list)),
            pinned_start: None,
        }
    }

    /// Whether the catalog's signing keys come from a signed key list.
    pub fn uses_key_list(&self) -> bool {
        self.trust_root.is_some()
    }

    pub fn into_poller(self) -> Result<StorePoller, String> {
        if let Some((root, bundled_list)) = self.trust_root {
            let url = validate_store_url(&self.url)?;
            let mut poller = StorePoller::with_trust_root(url, root, bundled_list)?;
            if let Some(key) = self.pinned_start {
                let public = decode_release_public_key(&key.public_key)
                    .map_err(|why| format!("pinned store public key: {why}"))?;
                poller.use_pinned_start_key(public);
            }
            Ok(poller)
        } else {
            let (url, keys) = validate_store(&self.url, &self.keys)?;
            StorePoller::new(url, keys).map_err(|error| error.to_string())
        }
    }

    /// The official catalog, checked with the keys in CortexKit's signed key lists.
    pub fn production() -> Self {
        let root = TrustRoot {
            key_id: PRODUCTION_ROOT_ID.into(),
            public_key: VerifyingKey::from_bytes(&PRODUCTION_ROOT_PUBLIC_KEY)
                .expect("the built-in root is a valid public key"),
        };
        let mut source = Self::with_trust_root(
            PRODUCTION_STORE_URL.into(),
            root,
            Some(PRODUCTION_KEY_LIST.to_vec()),
        );
        source.pinned_start = Some(PinnedKey::new(
            PRODUCTION_KEY_ID.into(),
            PRODUCTION_PUBLIC_KEY.into(),
        ));
        source
    }

    pub fn for_module(config_home: &Path) -> Self {
        // Older installations can still have this file. Check only for its
        // presence; its contents never determine what catalog the module trusts.
        if config_home.is_absolute()
            && config_home
                .join("cortexkit/fusiform.jsonc")
                .symlink_metadata()
                .is_ok()
        {
            tracing::info!("ignoring legacy fusiform.jsonc; using the official catalog");
        }
        Self::production()
    }
}

#[derive(Clone)]
pub struct PinnedKey {
    kid: String,
    public_key: String,
}

impl PinnedKey {
    pub fn new(kid: String, public_key: String) -> Self {
        Self { kid, public_key }
    }
}

pub type ReleaseKeys = BTreeMap<String, VerifyingKey>;

fn validate_store_url(url: &str) -> Result<Url, String> {
    let mut url = Url::parse(url).map_err(|err| format!("invalid store URL: {err}"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "store URL must be an HTTP(S) base URL without credentials, query, or fragment".into(),
        );
    }
    if !url.path().ends_with('/') {
        url.path_segments_mut()
            .map_err(|_| "store URL cannot be a base")?
            .push("");
    }
    Ok(url)
}

pub fn validate_store(url: &str, keys: &[PinnedKey]) -> Result<(Url, ReleaseKeys), String> {
    let url = validate_store_url(url)?;
    let mut pinned = BTreeMap::new();
    for key in keys {
        if key.kid.trim().is_empty() || pinned.contains_key(&key.kid) {
            return Err("store key ids must be nonempty and unique".into());
        }
        let value = decode_release_public_key(&key.public_key)
            .map_err(|err| format!("store public key: {err}"))?;
        pinned.insert(key.kid.clone(), value);
    }
    if pinned.is_empty() {
        return Err("store requires at least one pinned key".into());
    }
    Ok((url, pinned))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn legacy_settings_never_override_the_production_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cortexkit/fusiform.jsonc");
        fs::create_dir(path.parent().unwrap()).unwrap();
        for document in [
            r#"{"source":{"mode":"store","url":"https://example.test/catalog/","keys":[{"kid":"fixture-key","public_key":"YMEG61WYx6n19Xs44Q6FlEmsbEee_gvDnpl7GOjwz2U"}]}}"#,
            r#"{"source":{"mode":"models_dev"}}"#,
            "{ /* unfinished",
        ] {
            fs::write(&path, document).unwrap();
            let source = Source::for_module(dir.path());
            assert_eq!(source.url, "https://models.cortexkit.io/");
            assert!(source.keys.is_empty());
            let (root, list) = source.trust_root.unwrap();
            assert_eq!(root.key_id, "fleet-root-1");
            let list = cortexkit_trust::verify(&list.unwrap(), &root).unwrap();
            assert_eq!(list.seq(), 1);
        }
    }
}
