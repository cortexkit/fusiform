//! The module's own record of the catalog it last proved, kept in the vault.
//!
//! A program that can write only the catalog folder can change the stored rows
//! but not this record. At the next start, matching rows are served without
//! proving the whole signed history again.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_lease::verify_private;
use fusiform_store::{CatalogStore, SignedRows};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use subc_client_rs::{CallError, CallOptions, ConsumerOptions, SubcConsumer};
use subc_protocol::{BindIdentity, RouteTarget};
use tokio::{sync::Mutex, time::Instant};

use super::applied_proof::Floor;
use crate::files;

const NAME: &str = "applied-catalog";
const FORMAT: &str = "cortexkit-applied-catalog/v1";
const STORE_ID_FILE: &str = "catalog-store-id";
/// All modules start together, so the vault may need a moment.
pub(super) const PATIENCE: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_millis(250);
const CALL_TIMEOUT: Duration = Duration::from_secs(3);

/// Why a call to the vault gave no answer.
#[derive(Debug)]
pub enum VaultFailure {
    /// It may answer later: starting, restarting or busy.
    Unreachable(String),
    /// Asking again cannot help, for example without a vault on this computer.
    Refused(String),
}

/// Carries one request body to the vault on the module's own route.
#[async_trait]
pub trait VaultRoute: Send + Sync {
    async fn call(&self, body: Vec<u8>) -> Result<Vec<u8>, VaultFailure>;
}

/// The vault behind the daemon this module is attached to.
#[derive(Default)]
pub struct DaemonVault(Mutex<Option<Arc<SubcConsumer>>>);

#[async_trait]
impl VaultRoute for DaemonVault {
    async fn call(&self, body: Vec<u8>) -> Result<Vec<u8>, VaultFailure> {
        let mut consumer = self.0.lock().await;
        let connected = match consumer.as_ref() {
            Some(connected) => Arc::clone(connected),
            None => {
                let connected = SubcConsumer::connect_default(ConsumerOptions::default())
                    .await
                    .map_err(|error| VaultFailure::Unreachable(error.to_string()))?;
                Arc::clone(consumer.insert(Arc::new(connected)))
            }
        };
        let reply = connected
            .call(
                RouteTarget::ManagementSurface {
                    module_id: "claustrum".into(),
                },
                BindIdentity::new(crate::MODULE_ID, NAME),
                body,
                CallOptions {
                    timeout: CALL_TIMEOUT,
                    route_retry_deadline: CALL_TIMEOUT,
                    ..Default::default()
                },
            )
            .await;
        reply.map_err(|error| {
            let detail = error.to_string();
            match &error {
                CallError::Module(_) => VaultFailure::Refused(detail),
                other => match other.route_open_refusal() {
                    Some(refusal)
                        if !subc_client_rs::is_retryable_route_open_code(&refusal.code)
                            || refusal
                                .detail
                                .as_ref()
                                .and_then(|detail| detail.get("expected_back"))
                                .and_then(Value::as_bool)
                                == Some(false) =>
                    {
                        VaultFailure::Refused(detail)
                    }
                    _ => {
                        // A fresh connection also picks up a restarted daemon.
                        *consumer = None;
                        VaultFailure::Unreachable(detail)
                    }
                },
            }
        })
    }
}

#[derive(Debug)]
enum VaultReply {
    Success(Value),
    Error(String),
}

fn decode_reply(bytes: &[u8]) -> Result<VaultReply, VaultFailure> {
    #[derive(Deserialize)]
    struct Reply {
        result: Value,
    }
    #[derive(Deserialize)]
    struct Refusal {
        code: String,
        class: String,
    }
    let malformed = || VaultFailure::Refused("the vault sent an unreadable reply".into());
    let Reply { mut result } = serde_json::from_slice(bytes).map_err(|_| malformed())?;
    let Some(error) = result.get_mut("error") else {
        return Ok(VaultReply::Success(result));
    };
    let Refusal { code, class } = serde_json::from_value(error.take()).map_err(|_| malformed())?;
    if class == "transient" {
        return Err(VaultFailure::Unreachable(code));
    }
    Ok(VaultReply::Error(code))
}

/// What the module knew about its catalog when it last proved it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AppliedRecord {
    pub(super) format: String,
    /// The database this record describes, not only its contents.
    pub(super) store_id: String,
    pub(super) root_id: String,
    pub(super) list_seq: u64,
    pub(super) list_sha256: String,
    /// The releases it holds.
    pub(super) floor: Floor,
    /// How the build that wrote the rows stored releases.
    pub(super) storage_version: u32,
    pub(super) fingerprint: String,
    pub(super) signed_rows: SignedRows,
}

impl AppliedRecord {
    pub(super) fn format() -> String {
        FORMAT.into()
    }
}

/// What a restarted module knows from its record.
#[derive(Clone, Debug)]
pub(super) enum StartRecord {
    Known(Box<AppliedRecord>),
    /// The vault answered that this computer never recorded a catalog. A program
    /// that can write only the catalog folder cannot cause that answer.
    Never,
    /// There is no answer, or no record this build can read.
    Unknown,
}

impl StartRecord {
    pub(super) fn known(&self) -> Option<&AppliedRecord> {
        match self {
            Self::Known(record) => Some(record),
            Self::Never | Self::Unknown => None,
        }
    }
}

pub(super) struct RecordKeeper {
    vault: Arc<dyn VaultRoute>,
    patience: Duration,
    /// The stored bytes and version as last read or written.
    known: Option<(u64, Vec<u8>)>,
    /// The vault holds an item it cannot read back.
    corrupt: bool,
}

impl RecordKeeper {
    pub(super) fn new(vault: Arc<dyn VaultRoute>, patience: Duration) -> Self {
        Self {
            vault,
            patience,
            known: None,
            corrupt: false,
        }
    }

    /// The stored record. With `wait`, a vault that is still starting gets a while.
    pub(super) async fn load(&mut self, wait: bool) -> Result<StartRecord, String> {
        let patience = if wait { self.patience } else { Duration::ZERO };
        let started = Instant::now();
        loop {
            match self.read().await {
                Ok(()) => break,
                Err(VaultFailure::Refused(why)) => return Err(why),
                Err(VaultFailure::Unreachable(why)) if started.elapsed() >= patience => {
                    return Err(why)
                }
                Err(VaultFailure::Unreachable(_)) => tokio::time::sleep(RETRY).await,
            }
        }
        let Some((_, bytes)) = &self.known else {
            return Ok(if self.corrupt {
                StartRecord::Unknown
            } else {
                StartRecord::Never
            });
        };
        Ok(serde_json::from_slice::<AppliedRecord>(bytes)
            .ok()
            .filter(|record| record.format == FORMAT)
            .map_or(StartRecord::Unknown, |record| {
                StartRecord::Known(Box::new(record))
            }))
    }

    async fn read(&mut self) -> Result<(), VaultFailure> {
        #[derive(Deserialize)]
        struct Item {
            version: u64,
            value: String,
        }
        let reply = self
            .request("module_secret.get", json!({ "name": NAME }))
            .await?;
        self.corrupt = matches!(&reply, VaultReply::Error(code) if code == "corrupt");
        self.known = match reply {
            VaultReply::Success(item) => {
                let item: Item = serde_json::from_value(item)
                    .map_err(|_| VaultFailure::Refused("unreadable vault item".into()))?;
                // A value that is not base64 is replaced like any other
                // record this build cannot read.
                let bytes = STANDARD.decode(&item.value).unwrap_or_default();
                Some((item.version, bytes))
            }
            // A damaged item (`corrupt`) is replaced by a write without a version.
            VaultReply::Error(code) if code == "not_found" || code == "corrupt" => None,
            VaultReply::Error(code) => return Err(VaultFailure::Refused(code)),
        };
        Ok(())
    }

    /// Store the record if it changed since it was last read or written.
    pub(super) async fn save(&mut self, record: &AppliedRecord) -> Result<(), String> {
        let bytes = serde_json::to_vec(record).map_err(|error| error.to_string())?;
        for attempt in 0..2 {
            if self
                .known
                .as_ref()
                .is_some_and(|(_, known)| *known == bytes)
            {
                return Ok(());
            }
            let mut params = json!({ "name": NAME, "value": STANDARD.encode(&bytes) });
            if let Some((version, _)) = &self.known {
                params["expected_version"] = json!(version);
            }
            match self.request("module_secret.put", params).await {
                Ok(VaultReply::Success(stored)) => {
                    let version = stored["version"]
                        .as_u64()
                        .ok_or("the vault returned no version")?;
                    self.known = Some((version, bytes));
                    return Ok(());
                }
                // Another process or a restored vault moved on. Look once.
                Ok(VaultReply::Error(code))
                    if code == "module_secret_version_conflict" && attempt == 0 =>
                {
                    self.read().await.map_err(describe)?;
                }
                Ok(VaultReply::Error(code)) => return Err(code),
                Err(failure) => return Err(describe(failure)),
            }
        }
        Err("the vault record keeps changing".into())
    }

    async fn request(&self, method: &str, params: Value) -> Result<VaultReply, VaultFailure> {
        let body = json!({ "method": method, "params": params })
            .to_string()
            .into_bytes();
        decode_reply(&self.vault.call(body).await?)
    }
}

fn describe(failure: VaultFailure) -> String {
    match failure {
        VaultFailure::Unreachable(why) | VaultFailure::Refused(why) => why,
    }
}

/// A random name for this copy of the database. It lives beside the database
/// and not in it: a backup holds only the database, so a copy restored onto
/// another computer gets its own name.
pub(super) fn store_id(store: &CatalogStore) -> std::io::Result<String> {
    use std::io::Write as _;

    let path = store.path().with_file_name(STORE_ID_FILE);
    let known = std::fs::read_to_string(&path)
        .ok()
        .filter(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .filter(|_| verify_private(&path).is_ok());
    if let Some(id) = known {
        return Ok(id);
    }
    let id = crate::catalog_trust::random_id()?;
    files::replace(&path, |file| file.write_all(id.as_bytes()))?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &[u8] = include_bytes!("fixtures/module_secret_wire_contract.json");

    #[test]
    fn applied_record_reads_every_vault_reply_in_the_published_sample() {
        let sample: Value = serde_json::from_slice(SAMPLE).unwrap();
        for (code, body) in sample["refusals"].as_object().unwrap() {
            let reply = decode_reply(body.to_string().as_bytes());
            if matches!(code.as_str(), "vault_locked" | "store_error") {
                assert!(
                    matches!(&reply, Err(VaultFailure::Unreachable(why)) if why == code),
                    "{code}: {reply:?}"
                );
            } else {
                assert!(
                    matches!(&reply, Ok(VaultReply::Error(why)) if why == code),
                    "{code}: {reply:?}"
                );
            }
        }
        for (name, body) in sample["success"].as_object().unwrap() {
            let reply = decode_reply(body.to_string().as_bytes());
            let Ok(VaultReply::Success(value)) = reply else {
                panic!("{name}: {reply:?}");
            };
            assert_eq!(value, body["result"], "{name}");
        }
    }
}
