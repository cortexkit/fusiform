use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
};

use fusiform_release::{decode_release_public_key, VerifyingKey};
use reqwest::Url;
use serde::Deserialize;

pub mod managed;

// Production signed catalog store and its pinned release-verification key.
const PRODUCTION_STORE_URL: &str = "https://models.cortexkit.io/";
const PRODUCTION_KEY_ID: &str = "models-1";
const PRODUCTION_PUBLIC_KEY: &str = "YMEG61WYx6n19Xs44Q6FlEmsbEee_gvDnpl7GOjwz2U";
const REMOVED_MODE: &str =
    "models_dev mode has been removed; delete this file to use the production signed store";

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub source: Source,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Source {
    #[serde(rename = "mode", deserialize_with = "store_mode")]
    _mode: StoreMode,
    pub url: String,
    pub keys: Vec<PinnedKey>,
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
            _mode: StoreMode,
            url,
            keys,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoreMode;

fn store_mode<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<StoreMode, D::Error> {
    use serde::de::Error;
    match String::deserialize(deserializer)?.as_str() {
        "store" => Ok(StoreMode),
        "models_dev" => Err(D::Error::custom(REMOVED_MODE)),
        other => Err(D::Error::unknown_variant(other, &["store"])),
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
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

pub fn validate_store(url: &str, keys: &[PinnedKey]) -> Result<(Url, ReleaseKeys), String> {
    validate_source(url, keys).map_err(|problem| problem.message())
}

pub(crate) enum SourceProblem {
    Url(String),
    KeyIds,
    PublicKey(String),
    NoKeys,
}

impl SourceProblem {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Url(detail) | Self::PublicKey(detail) => detail.clone(),
            Self::KeyIds => "store key ids must be nonempty and unique".into(),
            Self::NoKeys => "store mode requires at least one pinned key".into(),
        }
    }
}

pub(crate) fn validate_source(
    url: &str,
    keys: &[PinnedKey],
) -> Result<(Url, ReleaseKeys), SourceProblem> {
    let mut url =
        Url::parse(url).map_err(|err| SourceProblem::Url(format!("invalid store URL: {err}")))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(SourceProblem::Url(
            "store URL must be an HTTP(S) base URL without credentials, query, or fragment".into(),
        ));
    }
    if !url.path().ends_with('/') {
        url.path_segments_mut()
            .map_err(|_| SourceProblem::Url("store URL cannot be a base".into()))?
            .push("");
    }
    let mut pinned = BTreeMap::new();
    for key in keys {
        if key.kid.trim().is_empty() || pinned.contains_key(&key.kid) {
            return Err(SourceProblem::KeyIds);
        }
        let value = decode_release_public_key(&key.public_key)
            .map_err(|err| SourceProblem::PublicKey(format!("store public key: {err}")))?;
        pinned.insert(key.kid.clone(), value);
    }
    if pinned.is_empty() {
        return Err(SourceProblem::NoKeys);
    }
    Ok((url, pinned))
}

impl Settings {
    pub(crate) fn file_in(config_home: &Path) -> PathBuf {
        config_home.join("cortexkit/fusiform.jsonc")
    }

    pub fn load() -> Result<Self, String> {
        Self::load_from(&Self::user_file()?)
    }

    pub fn user_file() -> Result<PathBuf, String> {
        fn absolute_env(name: &str) -> Option<PathBuf> {
            env::var_os(name)
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute())
        }
        let folder = if cfg!(windows) {
            absolute_env("APPDATA")
        } else {
            (cfg!(target_os = "linux"))
                .then(|| absolute_env("XDG_CONFIG_HOME"))
                .flatten()
                .or_else(|| absolute_env("HOME").map(|home| home.join(".config")))
        }
        .ok_or("cannot resolve the platform configuration folder")?;
        Ok(Self::file_in(&folder))
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(format!("{}: {err}", path.display())),
        };
        let contextual = |err: String| format!("{}: {err}", path.display());
        let parsed: Self = serde_json::from_slice(
            &json_without_comments(contents.as_bytes()).map_err(contextual)?,
        )
        .map_err(|err| contextual(err.to_string()))?;
        validate_store(&parsed.source.url, &parsed.source.keys).map_err(contextual)?;
        Ok(parsed)
    }
}

fn json_without_comments(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = input.to_vec();
    let mut at = 0;
    let mut string = false;
    while at < input.len() {
        match input[at] {
            b'"' => string = !string,
            b'\\' if string => at += 1,
            b'/' if !string && input.get(at + 1) == Some(&b'/') => {
                while at < input.len() && !matches!(input[at], b'\n' | b'\r') {
                    out[at] = b' ';
                    at += 1;
                }
                continue;
            }
            b'/' if !string && input.get(at + 1) == Some(&b'*') => {
                let start = at;
                let end = input[at + 2..]
                    .windows(2)
                    .position(|pair| pair == b"*/")
                    .ok_or("unterminated JSONC block comment")?;
                at += end + 4;
                for byte in &mut out[start..at] {
                    if !matches!(*byte, b'\n' | b'\r') {
                        *byte = b' ';
                    }
                }
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETUP_FILE: &str = r#"{"source":{"mode":"store","url":"https://models.cortexkit.io/","keys":[{"kid":"models-1","public_key":"YMEG61WYx6n19Xs44Q6FlEmsbEee_gvDnpl7GOjwz2U"}]}}"#;

    fn selected_store(settings: Settings) -> (Url, ReleaseKeys) {
        validate_store(&settings.source.url, &settings.source.keys).unwrap()
    }

    #[test]
    fn store_settings_missing_file_selects_production() {
        let dir = tempfile::tempdir().unwrap();
        let (url, keys) =
            selected_store(Settings::load_from(&dir.path().join("fusiform.jsonc")).unwrap());
        assert_eq!(url.as_str(), "https://models.cortexkit.io/");
        let expected =
            decode_release_public_key("YMEG61WYx6n19Xs44Q6FlEmsbEee_gvDnpl7GOjwz2U").unwrap();
        assert_eq!(keys, BTreeMap::from([("models-1".into(), expected)]));
    }

    #[test]
    fn store_settings_existing_setup_file_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fusiform.jsonc");
        fs::write(&path, SETUP_FILE).unwrap();
        let installed = selected_store(Settings::load_from(&path).unwrap());
        assert_eq!(installed, selected_store(Settings::default()));
    }

    #[test]
    fn store_settings_refuse_models_dev_with_delete_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fusiform.jsonc");
        fs::write(
            &path,
            r#"{/* explicit */ "source": {"mode":"models_dev"}} // done"#,
        )
        .unwrap();
        let error = Settings::load_from(&path).unwrap_err();
        assert!(
            error.contains("models_dev")
                && error.contains("delete")
                && error.contains("fusiform.jsonc"),
            "{error}"
        );
    }

    #[test]
    fn store_settings_validate_file_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fusiform.jsonc");
        fs::write(
            &path,
            r#"{"source":{"mode":"store","url":"https://example.test/store","keys":[]}}"#,
        )
        .unwrap();
        assert!(Settings::load_from(&path)
            .unwrap_err()
            .contains("at least one pinned key"));
        fs::write(&path, "{ /* unfinished").unwrap();
        assert!(Settings::load_from(&path)
            .unwrap_err()
            .contains("unterminated"));
    }
}
