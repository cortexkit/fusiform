use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader as AsyncBufReader},
    net::{TcpListener as AsyncTcpListener, TcpStream},
    sync::mpsc,
    task::JoinHandle,
    time::{self, Instant},
};

use super::*;

const RELEASE_PATH: &str = "v1/releases/1";

struct StreamingDownload {
    socket: TcpStream,
    received: mpsc::UnboundedReceiver<()>,
    result: JoinHandle<Result<Vec<u8>, String>>,
}

impl StreamingDownload {
    async fn start(
        path: &'static str,
        kind: FileKind,
        length: usize,
        encoding: &str,
        on_progress: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let listener = AsyncTcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let (send, received) = mpsc::unbounded_channel();
        let progress: Progress = Arc::new(move |event| {
            assert!(event == ProgressEvent::BodyChunk);
            on_progress();
            let _ = send.send(());
        });
        let result = tokio::spawn(async move {
            let poller = StorePoller::new(url, BTreeMap::new()).unwrap();
            Ok(poller.download(path, kind).await?.bytes(&progress).await?)
        });
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut reader = AsyncBufReader::new(&mut socket);
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
        }
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n{encoding}Connection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        Self {
            socket,
            received,
            result,
        }
    }

    async fn send_and_wait(&mut self, data: &[u8]) {
        self.socket.write_all(data).await.unwrap();
        assert_eq!(within_test_timeout(self.received.recv()).await, Some(()));
    }

    async fn finish(self) -> Result<Vec<u8>, String> {
        // Keep the connection open until the client finishes or times out.
        let result = within_test_timeout(self.result).await.unwrap();
        drop(self.socket);
        result
    }
}

async fn within_test_timeout<T>(future: impl std::future::Future<Output = T>) -> T {
    time::timeout(Duration::from_secs(5), future)
        .await
        .expect("local HTTP exchange did not finish")
}

async fn advance(duration: Duration) {
    // Advance only after the client observes the previous chunk. Resuming
    // avoids auto-advancing past a deadline while waiting on loopback I/O.
    time::pause();
    time::advance(duration).await;
    time::resume();
}

#[tokio::test]
async fn steady_download_outlasts_old_timeout_without_looking_stalled() {
    let signals = Arc::new(Signals::for_store("http://example.test/".into()));
    signals.store_opened();
    signals.attempted(0);
    let start = Instant::now();
    let elapsed_ms = move || start.elapsed().as_millis() as i64;
    let stamp = Arc::clone(&signals);
    let mut download =
        StreamingDownload::start(RELEASE_PATH, FileKind::Release, 19, "", move || {
            stamp.store_replay_progress(elapsed_ms());
        })
        .await;

    // Eighteen gaps of 45 seconds exceed a 90-second total deadline and
    // health's twelve-minute silence limit, without any individual stall.
    for _ in 0..18 {
        download.send_and_wait(b"a").await;
        advance(Duration::from_secs(45)).await;
    }
    let detail = |at_ms| crate::health::report(&signals, at_ms).detail.unwrap();
    assert!(elapsed_ms() > 12 * 60_000);
    assert_eq!(detail(elapsed_ms()), "waiting for verified store head");
    download.send_and_wait(b"b").await;
    assert_eq!(download.finish().await.unwrap(), b"aaaaaaaaaaaaaaaaaab");

    assert!(detail(elapsed_ms() + 13 * 60_000).contains("poll loop has had no activity"));
}

#[tokio::test]
async fn stalled_gzip_download_reports_path_bytes_and_read_timeout() {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(b"catalog").unwrap();
    encoder.flush().unwrap();
    let partial = encoder.get_ref().clone();
    let length = encoder.finish().unwrap().len();
    let mut download = StreamingDownload::start(
        RELEASE_PATH,
        FileKind::Release,
        length,
        "Content-Encoding: gzip\r\n",
        || {},
    )
    .await;
    download.send_and_wait(&partial).await;

    advance(Duration::from_secs(59)).await;
    assert!(!download.result.is_finished());
    advance(Duration::from_secs(2)).await;
    let error = download.finish().await.unwrap_err();
    assert!(
        error.starts_with("v1/releases/1: no data arrived for 60s after 7 decoded bytes:"),
        "{error}"
    );
    assert!(error.contains("timed out"), "{error}");
}

#[tokio::test]
async fn truncated_plain_download_reports_path_bytes_and_source() {
    let mut download =
        StreamingDownload::start(RELEASE_PATH, FileKind::Release, 4, "", || {}).await;
    download.send_and_wait(b"abc").await;
    drop(download.socket);
    let error = within_test_timeout(download.result)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        error.starts_with("v1/releases/1: download failed after 3 decoded bytes:"),
        "{error}"
    );
    assert!(error.contains("end of file"), "{error}");
}

#[tokio::test]
async fn head_download_keeps_its_short_total_deadline() {
    let mut download = StreamingDownload::start(HEAD_PATH, FileKind::Head, 3, "", || {}).await;
    download.send_and_wait(b"a").await;
    advance(Duration::from_secs(20)).await;
    download.send_and_wait(b"b").await;
    advance(Duration::from_secs(11)).await;
    let error = download.finish().await.unwrap_err();
    assert!(
        error.starts_with("v1/head: 30s download deadline exceeded after 2 decoded bytes:"),
        "{error}"
    );
}

#[tokio::test]
async fn small_gzip_body_cannot_exceed_the_decoded_limit() {
    let decoded = vec![b' '; 64 * 1024 + 1];
    assert!(gzip(&decoded).len() < 1024);
    let url = encoding_server(
        Arc::new(Mutex::new(BTreeMap::from([("/v1/head".into(), decoded)]))),
        Arc::default(),
        true,
    );
    let poller = StorePoller::new(url, BTreeMap::new()).unwrap();
    let progress: Progress = Arc::new(|_| {});
    let error = poller.head(&progress).await.unwrap_err();
    assert!(
        error.starts_with("v1/head: download exceeded 65536 decoded bytes (received 65537)"),
        "{error}"
    );
}

async fn fetch_key_list(body: Vec<u8>, compressed: bool) -> String {
    let path = "/.well-known/cortexkit-keys.json";
    let files = Arc::new(Mutex::new(BTreeMap::from([(path.into(), body)])));
    let url = encoding_server(files, Arc::default(), compressed);
    let root = cortexkit_trust::TrustRoot {
        key_id: "download-fixture-root".into(),
        public_key: SigningKey::from_bytes(&[25; 32]).verifying_key(),
    };
    let reader = key_list::Reader::new(&url).unwrap();
    let mut lists = key_list::Lists::new(root, None);
    let progress: Progress = Arc::new(|_| {});
    let fetched = reader
        .fetch(&mut lists, &ApplyWorker::default(), &progress)
        .await;
    fetched.expect_err("no signed list was served")
}

#[tokio::test]
async fn key_list_download_is_small_and_never_compressed() {
    let limit = cortexkit_trust::MAX_ENVELOPE_BYTES;
    let error = fetch_key_list(vec![b' '; limit + 1], false).await;
    assert!(
        error.starts_with(&format!(
            "store signing key list: download exceeded {limit} decoded bytes"
        )),
        "{error}"
    );
    // This server refuses a request that does not accept gzip.
    let error = fetch_key_list(b"{}".to_vec(), true).await;
    assert!(error.contains("HTTP 406"), "{error}");
}
