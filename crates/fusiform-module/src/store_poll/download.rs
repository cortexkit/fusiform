use std::{error::Error, fmt::Write as _, future::Future, io, net::IpAddr, time::Duration};

use bytes::Bytes;
use cortexkit_tls::{proxy, Fault};
use reqwest::{header::HeaderMap, Client, RequestBuilder, Response, StatusCode, Url};
use tokio::time::{error::Elapsed, timeout_at, Instant};

use super::{catalog_client, step, Progress, ProgressEvent};

pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const READ_TIMEOUT: Duration = Duration::from_secs(60);
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
const FILE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const FILE_ATTEMPTS: u8 = 3;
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

pub(super) enum DownloadError {
    Transport(String),
    Other(String),
}

impl From<String> for DownloadError {
    fn from(detail: String) -> Self {
        Self::Other(detail)
    }
}

impl From<DownloadError> for String {
    fn from(error: DownloadError) -> Self {
        match error {
            DownloadError::Transport(detail) | DownloadError::Other(detail) => detail,
        }
    }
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

pub(super) fn proxy_for_url(url: &Url) -> Option<proxy::Proxy> {
    proxy::for_target(url.scheme(), url.host_str()?, url.port_or_known_default()?)
}

/// What a person can do when no connection came about and only a script would
/// name the proxy, because scripts aren't run.
fn proxy_hint(setting: &proxy::ProxySetting) -> Option<&'static str> {
    match setting {
        proxy::ProxySetting::OnlyScript(proxy::ProxyScript::Address) => Some(
            "This computer takes its proxy from a script (PAC), which isn't supported; \
             enter the proxy's address in the settings of the CortexKit service.",
        ),
        // Windows has the detection switched on out of the box, so it doesn't
        // tell whether this network has a proxy at all.
        proxy::ProxySetting::OnlyScript(_) => {
            Some(
                "If your network needs a proxy, enter its address in the settings of the CortexKit service.",
            )
        }
        _ => None,
    }
}

async fn with_proxy_hint(detail: String, url: &Url) -> String {
    // Loopback is always direct, so a proxy cannot help a local download.
    if url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.to_canonical().is_loopback())
    }) {
        return detail;
    }
    let http = url.scheme() == "http";
    let hint = tokio::task::spawn_blocking(move || {
        let status = proxy::status();
        proxy_hint(if http { &status.http } else { &status.https })
    })
    .await
    .unwrap_or_default();
    match hint {
        Some(hint) => format!("{hint} {detail}"),
        None => detail,
    }
}

/// The sentence before the technical part, if the failure has one. The kind of a failed
/// poll is told from it, see [`super::PollFailure`].
fn problem(fault: &Fault, host: &str) -> Option<String> {
    match fault {
        Fault::Untrusted => Some(format!(
            "The certificate of {host} isn't trusted by this computer."
        )),
        Fault::Expired => Some(format!(
            "The certificate of {host} has expired or isn't valid yet; check this computer's clock."
        )),
        Fault::WrongHost => Some(format!("The certificate isn't valid for {host}.")),
        Fault::ProxyUnreachable => Some("The proxy couldn't be reached.".to_owned()),
        Fault::ProxyRefused => Some(format!("The proxy refused the connection to {host}.")),
        Fault::ProxyWantsSignIn => {
            Some(format!("The proxy requires sign-in to connect to {host}."))
        }
        _ => None,
    }
}

fn broken_body(error: &reqwest::Error) -> bool {
    let mut source = error.source();
    let mut wrapped = false;
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            // A short HTTP body has an I/O cause under the transport error.
            // A complete HTTP body with a short gzip stream has a decoder I/O
            // error directly under reqwest's wrappers and must not be retried.
            return io.raw_os_error().is_some()
                || matches!(
                    io.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::NotConnected
                )
                || (wrapped && io.kind() == io::ErrorKind::UnexpectedEof);
        }
        wrapped |= !cause.is::<reqwest::Error>();
        source = cause.source();
    }
    false
}

async fn request_failure(
    path: &str,
    received: usize,
    url: &Url,
    error: reqwest::Error,
) -> DownloadError {
    let url = error.url().unwrap_or(url);
    let host = url.host_str().unwrap_or("the catalog server");
    let fault = cortexkit_tls::fault(&error);
    let retryable = !matches!(
        fault,
        Fault::Untrusted
            | Fault::Expired
            | Fault::WrongHost
            | Fault::ProxyRefused
            | Fault::ProxyWantsSignIn
    ) && (error.is_request() || error.is_timeout() || broken_body(&error));
    let problem = problem(&fault, host);
    let detail = if !error.is_connect() && error.is_timeout() {
        failure(
            path,
            received,
            &format!("no data arrived for {}s", READ_TIMEOUT.as_secs()),
            error.source().unwrap_or(&error),
        )
    } else {
        failure(path, received, "download failed", &error)
    };
    let detail = match problem {
        Some(problem) => format!("{problem} {detail}"),
        None if error.is_connect() => with_proxy_hint(detail, url).await,
        None => detail,
    };
    if retryable {
        DownloadError::Transport(detail)
    } else {
        DownloadError::Other(detail)
    }
}

impl<'a> Download<'a> {
    /// Retry the whole transfer so the reader never keeps bytes from a failed response.
    pub(super) async fn fetch<T, F>(
        client: &Client,
        base: &Url,
        path: &'a str,
        kind: FileKind,
        mut read: impl FnMut(Self) -> F,
    ) -> Result<T, String>
    where
        F: Future<Output = Result<T, DownloadError>>,
    {
        let url = step(path, base.join(path))?;
        let deadline = Instant::now() + kind.limits().0;
        let mut fresh = None;
        let mut attempt = 1;
        loop {
            let request = fresh.as_ref().unwrap_or(client).get(url.clone());
            let result = match Self::send_before(request, path, kind, deadline).await {
                Ok(download) => read(download).await,
                Err(error) => Err(error),
            };
            match result {
                Err(DownloadError::Transport(detail))
                    if attempt < FILE_ATTEMPTS && Instant::now() < deadline =>
                {
                    // Keep pooling on the normal path, but never borrow a pooled
                    // HTTP/1 connection for a retry, even from a redirect.
                    if fresh.is_none() {
                        fresh = Some(step(
                            "build store retry client",
                            catalog_client().pool_max_idle_per_host(0).build(),
                        )?);
                    }
                    attempt += 1;
                    // The error names the file.
                    tracing::debug!(error = %detail, "retrying store file download");
                }
                result => return result.map_err(String::from),
            }
        }
    }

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
        let deadline = Instant::now() + kind.limits().0;
        Ok(Self::send_before(request, path, kind, deadline).await?)
    }

    async fn send_before(
        request: RequestBuilder,
        path: &'a str,
        kind: FileKind,
        deadline: Instant,
    ) -> Result<Self, DownloadError> {
        let (client, request) = request.build_split();
        let request = step(path, request)?;
        let url = request.url().clone();
        let target = url.clone();
        let (total, max_decoded) = kind.limits();
        // Warm the cache off Tokio; a redirect or an expiry between lookups can still refresh it.
        step(
            "read proxy settings",
            tokio::task::spawn_blocking(move || drop(proxy_for_url(&target))).await,
        )?;
        // Keep the total deadline separate from reqwest's read timer so an
        // active transfer that reaches the total doesn't look like a stall.
        let response = match timeout_at(deadline, client.execute(request)).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(request_failure(path, 0, &url, error).await),
            Err(error) => {
                return Err(with_proxy_hint(total_timeout(path, 0, total, error), &url)
                    .await
                    .into());
            }
        };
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

    pub(super) async fn require_success(self) -> Result<Self, DownloadError> {
        if let Err(error) = self.response.error_for_status_ref() {
            return Err(request_failure(self.path, 0, self.response.url(), error).await);
        }
        Ok(self)
    }

    pub(super) async fn chunk(
        &mut self,
        progress: &Progress,
    ) -> Result<Option<Bytes>, DownloadError> {
        let chunk = match timeout_at(self.deadline, self.response.chunk()).await {
            Ok(Ok(chunk)) => chunk,
            Ok(Err(error)) => {
                return Err(
                    request_failure(self.path, self.received, self.response.url(), error).await,
                );
            }
            Err(error) => {
                return Err(total_timeout(self.path, self.received, self.total, error).into());
            }
        };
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
            )
            .into());
        }
        if !chunk.is_empty() {
            progress(ProgressEvent::BodyChunk);
        }
        Ok(Some(chunk))
    }

    pub(super) async fn bytes(self, progress: &Progress) -> Result<Vec<u8>, DownloadError> {
        let mut download = self.require_success().await?;
        let mut bytes = Vec::new();
        while let Some(chunk) = download.chunk(progress).await? {
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use cortexkit_tls::proxy::{ProxyScript, ProxySetting};

    use super::{super::PollFailure, problem, proxy_hint};

    #[test]
    fn the_kind_of_a_failed_poll_is_told_from_each_sentence() {
        use cortexkit_tls::Fault;
        for (fault, kind) in [
            (Fault::Untrusted, PollFailure::Certificate),
            (Fault::WrongHost, PollFailure::Certificate),
            (Fault::Expired, PollFailure::CertificateDate),
            (Fault::ProxyUnreachable, PollFailure::Proxy),
            (Fault::ProxyRefused, PollFailure::Proxy),
            (Fault::ProxyWantsSignIn, PollFailure::Proxy),
        ] {
            let sentence = problem(&fault, "models.example").unwrap();
            let detail = format!("{sentence} v1/head: download failed after 0 decoded bytes: tls");
            assert_eq!(PollFailure::of(&detail, false), kind, "{detail}");
            // As the installation of the catalog passes it on.
            let within = format!("could not install the published catalog (new): {detail}");
            assert_eq!(PollFailure::of(&within, true), kind, "{within}");
        }
        let hint = |setting| proxy_hint(&setting).unwrap();
        let failed = "v1/head: download failed after 0 decoded bytes: dns error";
        for (detail, kind) in [
            (failed.to_owned(), PollFailure::Connection),
            (
                format!(
                    "{} {failed}",
                    hint(ProxySetting::OnlyScript(ProxyScript::Address))
                ),
                PollFailure::Proxy,
            ),
            // Ordinary on Windows, so it says nothing about a proxy.
            (
                format!(
                    "{} {failed}",
                    hint(ProxySetting::OnlyScript(ProxyScript::Detection))
                ),
                PollFailure::Connection,
            ),
        ] {
            assert_eq!(PollFailure::of(&detail, false), kind, "{detail}");
        }
    }

    #[test]
    fn only_a_proxy_that_a_script_names_gives_a_hint() {
        let script = proxy_hint(&ProxySetting::OnlyScript(ProxyScript::Address)).unwrap();
        assert!(script.contains("from a script"), "{script}");
        // Ordinary on Windows, so the text must not claim that a proxy is needed.
        let detection = proxy_hint(&ProxySetting::OnlyScript(ProxyScript::Detection)).unwrap();
        assert!(
            detection.starts_with("If your network needs"),
            "{detection}"
        );
    }
}
