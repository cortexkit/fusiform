//! The daemon as a second source of the signing key list.
//!
//! The model store must not be the only one that can tell a computer to stop
//! using its catalog. The daemon keeps its own copy of the list and hands out
//! the signed text. Its word proves nothing: every list is verified here, judged
//! and saved in the same order as a downloaded one.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use super::{key_list::Offer, StorePoller};

/// The daemon names this operation in `HELLO_ACK.subc_ops` if it has it.
pub const TRUST_KEYS_GET_OP: &str = "trust.keys_get";
/// A local read. The poll goes on with the model store's list if it takes longer.
const PATIENCE: Duration = Duration::from_secs(3);
/// The daemon downloads the list before it answers.
const REFRESH_PATIENCE: Duration = Duration::from_secs(30);

/// Why the daemon gave no list. This never says anything about the catalog.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyListError(pub String);

impl KeyListError {
    /// The daemon has no such operation.
    pub fn not_available() -> Self {
        Self("not_available".into())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Refresh {
    Advanced,
    Unchanged,
    /// Nothing new may be taken on, even with an envelope in the reply.
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyListReply {
    /// The exact signed text, or `None` if the daemon has no list.
    pub envelope: Option<String>,
    /// Set when the daemon was asked to refresh its list first.
    pub refresh: Option<Refresh>,
}

impl KeyListReply {
    pub fn decode(body: &[u8]) -> Result<Self, KeyListError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Source {
            Local,
        }
        #[derive(Deserialize)]
        struct Body {
            op: String,
            envelope: Option<String>,
            source: Option<Source>,
            refresh: Option<Refresh>,
        }
        let unreadable = || KeyListError("unreadable reply".into());
        let body: Body = serde_json::from_slice(body).map_err(|_| unreadable())?;
        if body.op != TRUST_KEYS_GET_OP || body.source.is_some() == body.refresh.is_some() {
            return Err(unreadable());
        }
        Ok(Self {
            envelope: body.envelope,
            refresh: body.refresh,
        })
    }
}

/// The body that asks for the daemon's list, or for a refreshed one.
pub fn request_body(refresh: bool) -> Vec<u8> {
    #[derive(Serialize)]
    struct Body {
        op: &'static str,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        refresh: bool,
    }
    serde_json::to_vec(&Body {
        op: TRUST_KEYS_GET_OP,
        refresh,
    })
    .expect("the request is plain JSON")
}

/// Asks the daemon on the module's own connection. An implementation answers
/// `not_available` without asking if the daemon did not name the operation.
#[async_trait]
pub trait KeyListRoute: Send + Sync {
    async fn get(&self, refresh: bool) -> Result<KeyListReply, KeyListError>;
}

/// A request sent as soon as the module starts.
pub struct EarlyList(JoinHandle<Result<KeyListReply, KeyListError>>);

impl EarlyList {
    pub fn request(route: Arc<dyn KeyListRoute>) -> Self {
        Self(tokio::spawn(async move { route.get(false).await }))
    }
}

pub(super) struct DaemonLists {
    route: Arc<dyn KeyListRoute>,
    /// The last problem that was logged, so that each is logged once.
    logged: Option<String>,
}

impl StorePoller {
    /// Also read the key list from the daemon. Without a key list configured
    /// the daemon is never asked.
    pub fn use_daemon_lists(&mut self, route: Arc<dyn KeyListRoute>) {
        if self.key_list.is_some() {
            self.daemon = Some(DaemonLists {
                route,
                logged: None,
            });
        }
    }

    /// Let the start check see the daemon's list if it has arrived. A start never
    /// waits for the daemon; the first poll asks again.
    pub async fn take_early_list(&mut self, early: EarlyList) {
        if early.0.is_finished() {
            if let Ok(answer) = early.0.await {
                self.take_answer(false, answer).await;
            }
        }
    }

    pub(super) async fn ask_daemon(&mut self, refresh: bool) -> Offer {
        let Some(daemon) = &self.daemon else {
            return Offer::Nothing;
        };
        let patience = if refresh { REFRESH_PATIENCE } else { PATIENCE };
        let answer = tokio::time::timeout(patience, daemon.route.get(refresh))
            .await
            .unwrap_or_else(|_| Err(KeyListError("no answer in time".into())));
        self.take_answer(refresh, answer).await
    }

    async fn take_answer(
        &mut self,
        refresh: bool,
        answer: Result<KeyListReply, KeyListError>,
    ) -> Offer {
        let envelope = match answer {
            Err(error) if error == KeyListError::not_available() => Ok(None),
            Err(KeyListError(code)) => Err(code),
            Ok(reply) if reply.refresh.is_some() != refresh => {
                Err("reply to another request".into())
            }
            Ok(reply) if reply.refresh == Some(Refresh::Failed) => {
                Err("could not refresh the list".into())
            }
            Ok(reply) => Ok(reply.envelope),
        };
        let offer = match (envelope, &self.key_list) {
            (Ok(envelope), Some(reader)) => {
                let local = reader.local();
                self.worker
                    .run("daemon's signing key list", move || {
                        local.offer(envelope.as_deref().map(str::as_bytes))
                    })
                    .await
            }
            (Err(why), Some(reader)) => {
                reader.local().withdraw_offer();
                Err(why)
            }
            (_, None) => Ok(Offer::Nothing),
        };
        let (offer, problem) = match offer {
            Ok(offer) => (offer, None),
            Err(why) => (Offer::Nothing, Some(why)),
        };
        if let Some(daemon) = &mut self.daemon {
            if let Some(why) = problem.as_ref().filter(|_| daemon.logged != problem) {
                eprintln!("fusiform: no signing key list from the daemon: {why}");
            }
            daemon.logged = problem;
        }
        offer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The text the daemon's own tests send and expect.
    const ENVELOPE: &str = "{ \"document\": \"{\\\"fixture\\\":true}\", \"key_id\": \"fleet-test-root-1\", \"signature\": \"test\" }\n";

    fn reply(fields: &str) -> Vec<u8> {
        let envelope = serde_json::to_string(ENVELOPE).unwrap();
        format!(r#"{{"op":"trust.keys_get","envelope":{envelope},{fields}}}"#).into_bytes()
    }

    #[test]
    fn daemon_list_bodies_match_the_daemons_bytes() {
        assert_eq!(request_body(false), br#"{"op":"trust.keys_get"}"#);
        assert_eq!(
            request_body(true),
            br#"{"op":"trust.keys_get","refresh":true}"#
        );
        let decoded = KeyListReply::decode(&reply(r#""source":"local""#)).unwrap();
        assert_eq!(decoded.envelope.as_deref(), Some(ENVELOPE));
        assert_eq!(decoded.refresh, None);
        for (name, outcome) in [
            ("advanced", Refresh::Advanced),
            ("unchanged", Refresh::Unchanged),
            ("failed", Refresh::Failed),
        ] {
            let decoded = KeyListReply::decode(&reply(&format!(r#""refresh":"{name}""#))).unwrap();
            assert_eq!(decoded.envelope.as_deref(), Some(ENVELOPE));
            assert_eq!(decoded.refresh, Some(outcome));
        }
        let empty = br#"{"op":"trust.keys_get","envelope":null,"source":"local"}"#;
        assert_eq!(KeyListReply::decode(empty).unwrap().envelope, None);

        for unreadable in [
            &br#"{"code":"not_available","message":"x"}"#[..],
            br#"{"op":"other","envelope":null,"source":"local"}"#,
            br#"{"op":"trust.keys_get","envelope":null}"#,
            br#"{"op":"trust.keys_get","envelope":null,"source":"remote"}"#,
            b"no JSON",
        ] {
            assert!(KeyListReply::decode(unreadable).is_err());
        }
    }
}
