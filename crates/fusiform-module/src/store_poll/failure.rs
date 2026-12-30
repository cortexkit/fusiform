//! What kind of failure a poll ended with, for the log, for health and for refusals.

/// The kind is told from the text, because an error passes through many steps that
/// keep only the text, and it can stand in the middle of a longer one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PollFailure {
    DiskFull,
    /// The server's certificate isn't trusted here, or it belongs to another name.
    Certificate,
    /// The certificate has expired or isn't valid yet, as far as this clock knows.
    CertificateDate,
    Proxy,
    HttpStatus,
    Timeout,
    Connection,
    /// The reply isn't the kind of file that was asked for.
    Unreadable,
    /// A signature, a hash or who signed it is wrong.
    Signature,
    /// The signing key list or the proof of the stored catalog stands in the way.
    KeyList,
    Vault,
    Other,
}

impl PollFailure {
    /// `trust` says that the failure is about the key list unless the text names
    /// something more exact.
    pub(crate) fn of(text: &str, trust: bool) -> Self {
        let says = |parts: &[&str]| parts.iter().any(|part| text.contains(part));
        if says(&["cannot be checked without the vault"]) {
            Self::Vault
        } else if fusiform_store::names_full_disk(text) {
            Self::DiskFull
        } else if says(&["has expired or isn't valid yet"]) {
            Self::CertificateDate
        } else if says(&["isn't trusted by this computer", "certificate isn't valid"]) {
            Self::Certificate
        } else if says(&[
            "The proxy couldn't be reached",
            "The proxy refused",
            "The proxy requires sign-in",
            "takes its proxy from a script",
        ]) {
            Self::Proxy
        } else if says(&["HTTP status ", ": HTTP "]) {
            Self::HttpStatus
        } else if says(&["no data arrived for", "download deadline exceeded"]) {
            Self::Timeout
        } else if says(&["download failed after"]) {
            Self::Connection
        } else if text.contains(" at line ") && text.contains(" column ") {
            Self::Unreadable
        } else if says(&["signature", "signer", "attest", "hash"]) {
            Self::Signature
        } else if trust {
            Self::KeyList
        } else {
            Self::Other
        }
    }

    /// The word for the log. It can leave this computer in a problem report, so it
    /// never holds anything from the error itself.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::DiskFull => "disk_full",
            Self::Certificate => "certificate",
            Self::CertificateDate => "certificate_date",
            Self::Proxy => "proxy",
            Self::HttpStatus => "http_status",
            Self::Timeout => "timeout",
            Self::Connection => "connection",
            Self::Unreadable => "unreadable",
            Self::Signature => "signature",
            Self::KeyList => "key_list",
            Self::Vault => "vault",
            Self::Other => "other",
        }
    }
}

/// Whether the network or the server kept a file of the history from arriving here. What
/// arrived and is wrong, or finds no room, is another problem.
pub(super) fn keeps_history_away(error: &str) -> bool {
    match PollFailure::of(error, false) {
        PollFailure::Certificate
        | PollFailure::CertificateDate
        | PollFailure::Proxy
        | PollFailure::HttpStatus
        | PollFailure::Timeout
        | PollFailure::Connection => true,
        // These files are read only after their hash was found right. So one that can't
        // be read did arrive, and only another build can read it.
        PollFailure::Unreadable => !error.contains("v1/history/"),
        PollFailure::DiskFull
        | PollFailure::Signature
        | PollFailure::KeyList
        | PollFailure::Vault
        | PollFailure::Other => false,
    }
}

/// The kinds that were logged since the last success. A network that fails now in one
/// way and now in another would otherwise fill the log with a line a minute.
#[derive(Default)]
pub(super) struct Named(Vec<PollFailure>);

impl Named {
    pub(super) fn is_new(&mut self, kind: PollFailure) -> bool {
        let is_new = !self.0.contains(&kind);
        if is_new {
            self.0.push(kind);
        }
        is_new
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

/// The failed polls since the last one that succeeded.
#[derive(Default)]
pub(super) struct Outage {
    failed: u64,
    named: Named,
}

impl Outage {
    pub(super) fn failed(&mut self, error: &str, trust: bool) {
        self.failed += 1;
        let kind = PollFailure::of(error, trust);
        if self.named.is_new(kind) {
            tracing::warn!(kind = kind.code(), error = %error, "checks of the model store fail");
        }
    }

    pub(super) fn ended(&mut self) {
        if self.failed > 0 {
            tracing::info!(count = self.failed, "checks of the model store work again");
        }
        *self = Self::default();
    }
}
