//! The module's own record of the catalog it last proved, kept in the vault.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_trust::VerifiedKeyList;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use subc_client_rs::{CallError, CallOptions, ConsumerOptions, SubcConsumer};
use subc_protocol::{BindIdentity, RouteTarget};
use tokio::sync::Mutex;

use super::bound::{Entry, Version};

const NAME: &str = "applied-catalog";
const FORMAT: &str = "cortexkit-applied-catalog/v2";
const CALL_TIMEOUT: Duration = Duration::from_secs(3);

/// Carries one request body to the vault on the module's own route.
#[async_trait]
pub trait VaultRoute: Send + Sync {
    async fn call(&self, body: Vec<u8>) -> Result<Vec<u8>, String>;
}

/// The vault behind the daemon this module is attached to.
#[derive(Default)]
pub struct DaemonVault(Mutex<Option<Arc<SubcConsumer>>>);

#[async_trait]
impl VaultRoute for DaemonVault {
    async fn call(&self, body: Vec<u8>) -> Result<Vec<u8>, String> {
        let mut consumer = self.0.lock().await;
        let connected = match consumer.as_ref() {
            Some(connected) => Arc::clone(connected),
            None => {
                let connected = SubcConsumer::connect_default(ConsumerOptions::default())
                    .await
                    .map_err(|error| error.to_string())?;
                Arc::clone(consumer.insert(Arc::new(connected)))
            }
        };
        let target = RouteTarget::ManagementSurface {
            module_id: "claustrum".into(),
        };
        let options = CallOptions {
            timeout: CALL_TIMEOUT,
            route_retry_deadline: CALL_TIMEOUT,
            ..Default::default()
        };
        let reply = connected
            .call(
                target,
                BindIdentity::new(crate::MODULE_ID, NAME),
                body,
                options,
            )
            .await;
        reply.map_err(|error| {
            if !matches!(error, CallError::Module(_)) {
                // A fresh connection also picks up a restarted daemon or vault.
                *consumer = None;
            }
            error.to_string()
        })
    }
}

#[derive(Debug)]
enum VaultReply {
    Success(Value),
    Error(String),
}

/// An error means that asking again later may work.
fn decode_reply(bytes: &[u8]) -> Result<VaultReply, String> {
    #[derive(Deserialize)]
    struct Reply {
        result: Value,
    }
    #[derive(Deserialize)]
    struct Refusal {
        code: String,
        class: String,
    }
    let malformed = |_| "the vault sent an unreadable reply".to_owned();
    let Reply { mut result } = serde_json::from_slice(bytes).map_err(malformed)?;
    let Some(error) = result.get_mut("error") else {
        return Ok(VaultReply::Success(result));
    };
    let Refusal { code, class } = serde_json::from_value(error.take()).map_err(malformed)?;
    if class == "transient" {
        return Err(code);
    }
    Ok(VaultReply::Error(code))
}

/// What this computer has proven, kept where a program that can write only the
/// catalog folder cannot change it.
///
/// It is written before the commit that it describes. After a stop in between, the
/// stored rows are still those of `applied`. Once they are those of `next`, that entry
/// takes the place of the other.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub(super) format: String,
    pub(super) root_id: String,
    pub(super) list_seq: u64,
    pub(super) list_sha256: String,
    /// The trust period when this was written. If the trust files name another one, one
    /// of the two is from another time.
    pub(super) trust_id: String,
    pub(super) refuted: Vec<Version>,
    pub(super) applied: Option<Entry>,
    pub(super) next: Option<Entry>,
}

impl Record {
    pub(super) fn new(list: &VerifiedKeyList, trust_id: String, refuted: &[Version]) -> Self {
        Self {
            format: FORMAT.into(),
            root_id: list.root().key_id.clone(),
            list_seq: list.seq(),
            list_sha256: list.document_digest_hex().into(),
            trust_id,
            refuted: refuted.to_vec(),
            applied: None,
            next: None,
        }
    }

    /// The releases that later ones have to contain, unless something refuses them.
    pub(super) fn bound(&self) -> Option<&Entry> {
        self.next.as_ref().or(self.applied.as_ref())
    }

    /// The entries that the stored rows can be those of, the newest first.
    pub(super) fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.next.iter().chain(&self.applied)
    }
}

pub(super) struct Vault {
    route: Arc<dyn VaultRoute>,
    /// The stored bytes and version as last read or written.
    known: Option<(u64, Vec<u8>)>,
    /// `known` is what the vault holds. Nothing is written otherwise.
    read: bool,
    /// The vault said that it has no such item, which is more than that this build
    /// can't read one.
    absent: bool,
}

impl Vault {
    pub(super) fn new(route: Arc<dyn VaultRoute>) -> Self {
        Self {
            route,
            known: None,
            read: false,
            absent: false,
        }
    }

    pub(super) fn has_no_record(&self) -> bool {
        self.read && self.absent
    }

    pub(super) fn is_read(&self) -> bool {
        self.read
    }

    /// The record, or `None` if there is none that this build can read.
    pub(super) async fn load(&mut self) -> Result<Option<Record>, String> {
        #[derive(Deserialize)]
        struct Item {
            version: u64,
            value: String,
        }
        let reply = self.request("module_secret.get", json!({ "name": NAME }));
        let reply = reply.await?;
        self.absent = matches!(&reply, VaultReply::Error(code) if code == "not_found");
        self.known = match reply {
            VaultReply::Success(item) => {
                let item: Item =
                    serde_json::from_value(item).map_err(|_| "unreadable vault item".to_owned())?;
                // A value that is not base64 is replaced like any other record this
                // build cannot read.
                Some((
                    item.version,
                    STANDARD.decode(&item.value).unwrap_or_default(),
                ))
            }
            // A damaged item (`corrupt`) is replaced by a write without a version.
            VaultReply::Error(code) if code == "not_found" || code == "corrupt" => None,
            VaultReply::Error(code) => return Err(code),
        };
        self.read = true;
        let record = self.known.as_ref();
        let record = record.and_then(|(_, bytes)| serde_json::from_slice::<Record>(bytes).ok());
        Ok(record.filter(|record| record.format == FORMAT))
    }

    /// Store the record if it changed since it was last read or written.
    pub(super) async fn save(&mut self, record: &Record) -> Result<(), String> {
        let bytes = serde_json::to_vec(record).map_err(|error| error.to_string())?;
        if !self.read {
            return Err("the vault record was not read yet".into());
        }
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
        // After an error the write may have worked all the same, or another process
        // may have changed the record. Then it is read again first.
        self.read = false;
        self.absent = false;
        match self.request("module_secret.put", params).await? {
            VaultReply::Success(stored) => {
                let version = stored["version"].as_u64();
                let version = version.ok_or("the vault returned no version")?;
                self.known = Some((version, bytes));
                self.read = true;
                Ok(())
            }
            VaultReply::Error(code) => Err(code),
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<VaultReply, String> {
        let body = json!({ "method": method, "params": params })
            .to_string()
            .into_bytes();
        decode_reply(&self.route.call(body).await?)
    }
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
                    matches!(&reply, Err(why) if why == code),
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
