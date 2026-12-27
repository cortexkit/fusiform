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
use tokio::sync::SetOnce;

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

pub(super) struct DaemonLists {
    route: Arc<dyn KeyListRoute>,
    /// The last problem that was logged, so that each is logged once.
    logged: Option<String>,
}

impl DaemonLists {
    pub(super) fn new(route: Arc<dyn KeyListRoute>) -> Self {
        Self {
            route,
            logged: None,
        }
    }

    /// The daemon's signed list, if it has one and answers in time.
    pub(super) async fn ask(&mut self, refresh: bool) -> Option<String> {
        let envelope = self.request(refresh).await;
        let problem = envelope.as_ref().err();
        if let Some(why) = problem.filter(|_| self.logged.as_ref() != problem) {
            tracing::warn!(why = %why, "no signing key list from the daemon");
        }
        self.logged = problem.cloned();
        envelope.ok().flatten()
    }

    /// Look only at the daemon's cache. The online poll reports daemon failures.
    pub(super) async fn cached(&self) -> Option<String> {
        self.request(false).await.ok().flatten()
    }

    async fn request(&self, refresh: bool) -> Result<Option<String>, String> {
        let patience = if refresh { REFRESH_PATIENCE } else { PATIENCE };
        let answer = tokio::time::timeout(patience, self.route.get(refresh))
            .await
            .unwrap_or_else(|_| Err(KeyListError("no answer in time".into())));
        match answer {
            Err(error) if error == KeyListError::not_available() => Ok(None),
            Err(KeyListError(code)) => Err(code),
            Ok(reply) if reply.refresh.is_some() != refresh => {
                Err("reply to another request".into())
            }
            Ok(reply) if reply.refresh == Some(Refresh::Failed) => {
                Err("could not refresh the list".into())
            }
            Ok(reply) => Ok(reply.envelope),
        }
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
