use std::{error::Error, fmt::Write as _, time::Duration};

use bytes::Bytes;
use reqwest::{header::HeaderMap, Client, RequestBuilder, Response, StatusCode, Url};
use tokio::time::{error::Elapsed, timeout_at, Instant};

use super::{step, Progress, ProgressEvent};

pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const READ_TIMEOUT: Duration = Duration::from_secs(60);
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const FILE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MIB: usize = 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) enum FileKind {
    KeyList,
    Head,
    Release,
    Snapshot,
    HistoryBase,
    HistoryDay,
}

impl FileKind {
    fn limits(self) -> (Duration, usize) {
        // The history base is about 133 MB decoded and never changes once it is
        // published. A day file holds all releases of one day, so it gets more
        // room than a single release.
        match self {
            Self::KeyList => (HEAD_TIMEOUT, cortexkit_trust::MAX_ENVELOPE_BYTES),
            Self::Head => (HEAD_TIMEOUT, 64 * 1024),
            Self::Release => (FILE_TIMEOUT, 128 * MIB),
            Self::Snapshot => (FILE_TIMEOUT, 128 * MIB),
            Self::HistoryBase => (FILE_TIMEOUT, 512 * MIB),
            Self::HistoryDay => (FILE_TIMEOUT, 256 * MIB),
        }
    }
}

pub(super) struct Download<'a> {
    path: &'a str,
    response: Response,
    deadline: Instant,
    total: Duration,
    max_decoded: usize,
    received: usize,
}

fn failure(path: &str, received: usize, reason: &str, error: &dyn Error) -> String {
    let mut detail = format!("{path}: {reason} after {received} decoded bytes: {error}");
    let mut source = error.source();
    while let Some(cause) = source {
        let _ = write!(detail, ": {cause}");
        source = cause.source();
    }
    detail
}

fn total_timeout(path: &str, received: usize, total: Duration, error: Elapsed) -> String {
    failure(
        path,
        received,
        &format!("{}s download deadline exceeded", total.as_secs()),
        &error,
    )
}

fn connection_problem(error: &reqwest::Error) -> Option<String> {
    let host = error.url()?.host_str()?;
    let mut source = error.source();
    while let Some(cause) = source {
        if matches!(
            cause.downcast_ref::<rustls::Error>(),
            Some(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer
            ))
        ) {
            return Some(format!(
                "The certificate of {host} isn't trusted by this computer."
            ));
        }
        // An I/O error's source can skip the wrapped TLS error itself.
        source = cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            .map(|inner| inner as &dyn Error)
            .or_else(|| cause.source());
        if source.is_none() {
            // Reqwest's CONNECT tunnel error type is not publicly exported.
            match cause.to_string().as_str() {
                "tunnel error: proxy authorization required" => {
                    return Some(format!("The proxy requires sign-in to connect to {host}."));
                }
                "tunnel error: unsuccessful" => {
                    return Some(format!("The proxy refused the connection to {host}."));
                }
                _ => {}
            }
        }
    }
    None
}

fn request_failure(path: &str, received: usize, error: reqwest::Error) -> String {
    if error.is_connect() {
        let detail = failure(path, received, "download failed", &error);
        match connection_problem(&error) {
            Some(problem) => format!("{problem} {detail}"),
            None => detail,
        }
    } else if error.is_timeout() {
        failure(
            path,
            received,
            &format!("no data arrived for {}s", READ_TIMEOUT.as_secs()),
            error.source().unwrap_or(&error),
        )
    } else {
        failure(path, received, "download failed", &error)
    }
}

impl<'a> Download<'a> {
    pub(super) async fn get(
        client: &Client,
        base: &Url,
        path: &'a str,
        kind: FileKind,
    ) -> Result<Self, String> {
        let url = step(path, base.join(path))?;
        Self::send(client.get(url), path, kind).await
    }

    /// `path` names the file in messages.
    pub(super) async fn send(
        request: RequestBuilder,
        path: &'a str,
        kind: FileKind,
    ) -> Result<Self, String> {
        let (total, max_decoded) = kind.limits();
        let deadline = Instant::now() + total;
        // Keep the total deadline separate from reqwest's read timer so an
        // active transfer that reaches the total doesn't look like a stall.
        let response = timeout_at(deadline, request.send())
            .await
            .map_err(|error| total_timeout(path, 0, total, error))?
            .map_err(|error| request_failure(path, 0, error))?;
        Ok(Self {
            path,
            response,
            deadline,
            total,
            max_decoded,
            received: 0,
        })
    }

    pub(super) fn status(&self) -> StatusCode {
        self.response.status()
    }

    pub(super) fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }

    pub(super) fn missing(&self) -> bool {
        matches!(
            self.response.status(),
            StatusCode::NOT_FOUND | StatusCode::GONE
        )
    }

    pub(super) fn require_success(self) -> Result<Self, String> {
        self.response
            .error_for_status_ref()
            .map_err(|error| request_failure(self.path, 0, error))?;
        Ok(self)
    }

    pub(super) async fn chunk(&mut self, progress: &Progress) -> Result<Option<Bytes>, String> {
        let chunk = timeout_at(self.deadline, self.response.chunk())
            .await
            .map_err(|error| total_timeout(self.path, self.received, self.total, error))?
            .map_err(|error| request_failure(self.path, self.received, error))?;
        let Some(chunk) = chunk else {
            return Ok(None);
        };
        // The length header counts wire bytes, and reqwest removes it for
        // gzip. Bound the decoded bytes before storing them in memory or on disk.
        self.received += chunk.len();
        if self.received > self.max_decoded {
            return Err(format!(
                "{}: download exceeded {} decoded bytes (received {})",
                self.path, self.max_decoded, self.received
            ));
        }
        if !chunk.is_empty() {
            progress(ProgressEvent::BodyChunk);
        }
        Ok(Some(chunk))
    }

    pub(super) async fn bytes(self, progress: &Progress) -> Result<Vec<u8>, String> {
        let mut download = self.require_success()?;
        let mut bytes = Vec::new();
        while let Some(chunk) = download.chunk(progress).await? {
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}
