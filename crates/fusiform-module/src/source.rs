use std::{collections::BTreeMap, path::Path};

use fusiform_release::{decode_release_public_key, VerifyingKey};
use reqwest::Url;

use crate::store_poll::StorePoller;

// Production signed catalog store and its pinned release-verification key.
const PRODUCTION_STORE_URL: &str = "https://models.cortexkit.io/";
const PRODUCTION_KEY_ID: &str = "models-1";
const PRODUCTION_PUBLIC_KEY: &str = "YMEG61WYx6n19Xs44Q6FlEmsbEee_gvDnpl7GOjwz2U";

pub struct Source {
    pub url: String,
    pub keys: Vec<PinnedKey>,
    trust_root: Option<(cortexkit_trust::TrustRoot, Option<Vec<u8>>)>,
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
        }
    }

    /// Trust the model keys in lists signed by `root`. A build that changes the
    /// root also carries the first list signed by it, because lists saved under
    /// the previous root grant nothing.
    pub fn with_trust_root(
        url: String,
        root: cortexkit_trust::TrustRoot,
        bundled_list: Option<Vec<u8>>,
    ) -> Self {
        Self {
            url,
            keys: Vec::new(),
            trust_root: Some((root, bundled_list)),
        }
    }

    /// Whether the catalog's signing keys come from a signed key list.
    pub fn uses_key_list(&self) -> bool {
        self.trust_root.is_some()
    }

    pub fn into_poller(self, store_path: &Path) -> Result<StorePoller, String> {
        if let Some((root, bundled_list)) = self.trust_root {
            let url = validate_store_url(&self.url)?;
            StorePoller::with_trust_root(url, root, bundled_list, store_path)
        } else {
            let (url, keys) = validate_store(&self.url, &self.keys)?;
            StorePoller::new(url, keys).map_err(|error| error.to_string())
        }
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
            eprintln!("INFO fusiform: ignoring legacy fusiform.jsonc; using the official catalog");
        }
        Self::default()
    }
}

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
        let public_key =
            decode_release_public_key("YMEG61WYx6n19Xs44Q6FlEmsbEee_gvDnpl7GOjwz2U").unwrap();
        let expected_keys = BTreeMap::from([("models-1".into(), public_key)]);
        for document in [
            r#"{"source":{"mode":"store","url":"https://example.test/catalog/","keys":[{"kid":"fixture-key","public_key":"YMEG61WYx6n19Xs44Q6FlEmsbEee_gvDnpl7GOjwz2U"}]}}"#,
            r#"{"source":{"mode":"models_dev"}}"#,
            "{ /* unfinished",
        ] {
            fs::write(&path, document).unwrap();
            let Source {
                url,
                keys,
                trust_root,
            } = Source::for_module(dir.path());
            assert!(trust_root.is_none());
            let (url, keys) = validate_store(&url, &keys).unwrap();
            assert_eq!(url.as_str(), "https://models.cortexkit.io/");
            assert_eq!(keys, expected_keys);
        }
    }
}
