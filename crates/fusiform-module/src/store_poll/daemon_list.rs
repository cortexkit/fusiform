//! The daemon as a second source of the signing key list.
//!
//! The model store must not be the only one that can tell a computer to stop
//! using its catalog. The daemon keeps its own copy of the list and hands out
//! the signed text. Its word proves nothing: every list is verified here, judged
//! and saved in the same order as a downloaded one.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
pub use subc_client_rs::TrustKeysRefresh as Refresh;
use subc_client_rs::{ModuleHandle, TrustKeysError, TrustKeysResult};
use tokio::{sync::SetOnce, task::JoinHandle};

use super::{key_list::Offer, StorePoller};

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

impl From<TrustKeysError> for KeyListError {
    fn from(error: TrustKeysError) -> Self {
        match error {
            // Nothing was sent.
            TrustKeysError::Unsupported => Self::not_available(),
            // The daemon's code, for example `busy`. While the service is being
            // upgraded, the client itself refuses with `module_reloading`.
            TrustKeysError::Refused(body) => Self(body.code),
            // No answer: a lost connection, a timeout or an unreadable reply.
            error => Self(error.to_string()),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyListReply {
    /// The exact signed text, or `None` if the daemon has no list.
    pub envelope: Option<String>,
    /// Set when the daemon was asked to refresh its list first.
    pub refresh: Option<Refresh>,
}

/// Asks the daemon on the module's own connection. An implementation answers
/// `not_available` without asking if the daemon did not name the operation.
#[async_trait]
pub trait KeyListRoute: Send + Sync {
    async fn get(&self, refresh: bool) -> Result<KeyListReply, KeyListError>;
}

/// The daemon this module is attached to.
#[derive(Default)]
pub struct DaemonKeyLists(SetOnce<ModuleHandle>);

impl DaemonKeyLists {
    /// The handle stays valid when the connection moves to an upgraded daemon.
    pub fn connect(&self, handle: ModuleHandle) {
        let _ = self.0.set(handle);
    }
}

#[async_trait]
impl KeyListRoute for DaemonKeyLists {
    async fn get(&self, refresh: bool) -> Result<KeyListReply, KeyListError> {
        // The client hands out the handle only after the start has begun, so the
        // first request may have to wait for it. The caller limits the wait.
        let reply = self.0.wait().await.trust_keys_get(refresh).await?;
        Ok(KeyListReply {
            envelope: reply.envelope,
            refresh: match reply.result {
                TrustKeysResult::Local { .. } => None,
                TrustKeysResult::Refreshed { refresh } => Some(refresh),
            },
        })
    }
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

    #[test]
    fn daemon_list_failures_keep_their_cause() {
        let refused = |code: &str| {
            TrustKeysError::Refused(Box::new(subc_protocol::ErrorBody::new(code, "why")))
        };
        for (error, expected) in [
            (TrustKeysError::Unsupported, "not_available"),
            (refused("not_available"), "not_available"),
            (refused("busy"), "busy"),
            (refused("module_reloading"), "module_reloading"),
            (
                TrustKeysError::ConnectionClosed,
                "connection closed before the signing key list arrived",
            ),
            (
                TrustKeysError::Timeout,
                "signing key list request timed out",
            ),
            (
                TrustKeysError::Protocol("no JSON".into()),
                "invalid signing key list reply: no JSON",
            ),
        ] {
            assert_eq!(KeyListError::from(error), KeyListError(expected.into()));
        }
    }
}
