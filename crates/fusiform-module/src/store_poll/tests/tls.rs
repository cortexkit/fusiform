use std::{io::Write, path::Path, process::Command, sync::Arc, time::Duration};

use rcgen::{BasicConstraints, Certificate, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use rustls::{pki_types::PrivatePkcs8KeyDer, ServerConfig};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::TlsAcceptor;

use super::{FileKind, Progress, ReleaseKeys, StorePoller, Url, HEAD_PATH};

const TEST_ROOTS: &str = "FUSIFORM_TEST_TLS_ROOTS";
const TEST_MODE: &str = "FUSIFORM_TEST_PROXY_MODE";
const PROXY_USER: &str = "private-proxy-user";
const PROXY_PASSWORD: &str = "private-proxy-password";
const PROXY_HOST: &str = "localhost";
const CATALOG_HOST: &str = "models.example";
const BYPASS_HOST: &str = "models.direct.example";

#[tokio::test]
async fn catalog_tls_uses_computer_roots() {
    if let Some(roots) = std::env::var_os(TEST_ROOTS) {
        timeout(Duration::from_secs(10), async {
            let url = Url::parse(&format!("https://{CATALOG_HOST}/")).unwrap();
            if std::env::var(TEST_MODE).as_deref() == Ok("socks") {
                assert_eq!(download(url).await.unwrap(), b"catalog");
            } else {
                check_downloads(Path::new(&roots), url).await;
            }
        })
        .await
        .expect("local download did not finish");
        return;
    }

    // The certificate cache and environment belong to the whole process. Use
    // a child so the override avoids reading the real trust store without
    // affecting any other test.
    let folder = tempfile::tempdir().unwrap();
    let roots = folder.path().join("roots.pem");
    let (company, issuer) = authority("Test proxy tunnel CA");
    std::fs::write(&roots, company.pem()).unwrap();
    let tls = server_tls(&issuer, CATALOG_HOST);

    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = proxy.local_addr().unwrap().port();
    let proxy_url = format!("http://{PROXY_USER}:{PROXY_PASSWORD}@{PROXY_HOST}:{port}");
    let proxy = tokio::spawn(connect_proxy(proxy, tls.clone()));
    run_child(&roots, proxy_url, "connect").await;
    proxy.await.unwrap();

    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("socks5://{}", proxy.local_addr().unwrap());
    let proxy = tokio::spawn(socks_proxy(proxy, tls));
    run_child(&roots, proxy_url, "socks").await;
    proxy.await.unwrap();
}

async fn run_child(roots: &Path, proxy_url: String, mode: &'static str) {
    let roots = roots.to_owned();
    let output = tokio::task::spawn_blocking(move || {
        let (_, module) = module_path!().split_once("::").unwrap();
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{module}::catalog_tls_uses_computer_roots"),
            ])
            .env(TEST_ROOTS, &roots)
            .env(TEST_MODE, mode)
            .env("SSL_CERT_FILE", &roots)
            .env_remove("SSL_CERT_DIR")
            // Neither scheme needs the machine's settings, even if a download fails.
            .env("HTTP_PROXY", &proxy_url)
            .env("HTTPS_PROXY", &proxy_url)
            .env("NO_PROXY", "127.0.0.1,*.direct.example")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn check_downloads(roots: &Path, url: Url) {
    let (company, issuer) = authority("Test company CA");
    std::fs::OpenOptions::new()
        .append(true)
        .open(roots)
        .unwrap()
        .write_all(company.pem().as_bytes())
        .unwrap();
    let (_, stranger) = authority("Untrusted test CA");
    let refused = local_download(&stranger, "127.0.0.1", false)
        .await
        .unwrap_err();
    assert!(
        refused.starts_with("The certificate of 127.0.0.1 isn't trusted by this computer."),
        "{refused}"
    );
    assert!(!cortexkit_tls::used_computer_list());

    assert_eq!(
        local_download(&issuer, "127.0.0.1", true).await.unwrap(),
        b"catalog"
    );
    assert!(cortexkit_tls::used_computer_list());

    assert_eq!(
        local_download(&issuer, BYPASS_HOST, true).await.unwrap(),
        b"catalog"
    );
    assert_eq!(download(url.clone()).await.unwrap(), b"catalog");
    let refused = download(url.clone()).await.unwrap_err();
    assert!(
        refused.starts_with("The proxy refused the connection to models.example."),
        "{refused}"
    );

    let sign_in = download(url.clone()).await.unwrap_err();
    assert!(
        sign_in.starts_with("The proxy requires sign-in to connect to models.example."),
        "{sign_in}"
    );
    let unreachable = download(url).await.unwrap_err();
    assert!(
        unreachable.starts_with("The proxy couldn't be reached."),
        "{unreachable}"
    );
    for error in [refused, sign_in, unreachable] {
        assert!(
            error.contains("v1/head: download failed after 0 decoded bytes:"),
            "{error}"
        );
        for secret in [PROXY_USER, PROXY_PASSWORD, PROXY_HOST] {
            assert!(!error.contains(secret), "proxy detail leaked: {error}");
        }
        assert!(!error.contains("CortexKit service"), "{error}");
    }
}

fn authority(name: &str) -> (Certificate, Issuer<'static, KeyPair>) {
    let mut params = CertificateParams::new(vec![]).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, name);
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    (cert, Issuer::new(params, key))
}

fn server_tls(issuer: &Issuer<'_, KeyPair>, host: &str) -> TlsAcceptor {
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec![host.into()])
        .unwrap()
        .signed_by(&key, issuer)
        .unwrap();
    let mut config = ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
    )
    .unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    TlsAcceptor::from(Arc::new(config))
}

async fn local_download(
    issuer: &Issuer<'_, KeyPair>,
    host: &str,
    trusted: bool,
) -> Result<Vec<u8>, String> {
    let tls = server_tls(issuer, host);
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    let url = Url::parse(&format!("https://{host}:{}/", address.port())).unwrap();
    let task = tokio::spawn(async move {
        let (socket, _) = server.accept().await.unwrap();
        serve_catalog(socket, &tls, trusted).await;
    });
    let mut poller = StorePoller::new(url, ReleaseKeys::new()).unwrap();
    poller.client = super::super::catalog_client()
        .resolve(host, address)
        .build()
        .unwrap();
    let result = download_with(&poller).await;
    if trusted && result.is_err() {
        task.abort();
        return result;
    }
    task.await.unwrap();
    result
}

async fn serve_catalog(socket: TcpStream, tls: &TlsAcceptor, trusted: bool) {
    let stream = tls.accept(socket).await;
    if !trusted {
        assert!(stream.is_err());
        return;
    }
    let mut stream = stream.unwrap();
    assert_eq!(
        stream.get_ref().1.alpn_protocol(),
        Some(b"http/1.1".as_slice())
    );
    let request = read_request(BufReader::new(&mut stream)).await;
    assert_eq!(request, "GET /v1/head HTTP/1.1\r\n");
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\ncatalog")
        .await
        .unwrap();
    stream.shutdown().await.unwrap();
}

async fn download(url: Url) -> Result<Vec<u8>, String> {
    let poller = StorePoller::new(url, ReleaseKeys::new()).unwrap();
    download_with(&poller).await
}

async fn download_with(poller: &StorePoller) -> Result<Vec<u8>, String> {
    let progress: Progress = Arc::new(|_| {});
    Ok(poller
        .download(HEAD_PATH, FileKind::Head)
        .await?
        .bytes(&progress)
        .await?)
}

async fn accept_connect(proxy: &TcpListener) -> TcpStream {
    let (mut stream, _) = proxy.accept().await.unwrap();
    let request = read_request(BufReader::new(&mut stream)).await;
    assert_eq!(request, "CONNECT models.example:443 HTTP/1.1\r\n");
    stream
}

async fn connect_proxy(proxy: TcpListener, tls: TlsAcceptor) {
    let mut stream = accept_connect(&proxy).await;
    stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .unwrap();
    serve_catalog(stream, &tls, true).await;

    accept_connect(&proxy)
        .await
        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();

    let mut stream = accept_connect(&proxy).await;
    // Close the listening socket before the child tries its final request.
    drop(proxy);
    stream
        .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
}

async fn socks_proxy(proxy: TcpListener, tls: TlsAcceptor) {
    let (mut stream, _) = proxy.accept().await.unwrap();
    let mut greeting = [0; 3];
    stream.read_exact(&mut greeting).await.unwrap();
    assert_eq!(greeting, [5, 1, 0]);
    stream.write_all(&[5, 0]).await.unwrap();

    let mut request = [0; 5];
    stream.read_exact(&mut request).await.unwrap();
    assert_eq!(request, [5, 1, 0, 3, CATALOG_HOST.len() as u8]);
    let mut address = vec![0; CATALOG_HOST.len() + 2];
    stream.read_exact(&mut address).await.unwrap();
    assert_eq!(&address[..CATALOG_HOST.len()], CATALOG_HOST.as_bytes());
    assert_eq!(&address[CATALOG_HOST.len()..], &443u16.to_be_bytes());
    stream
        .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
        .await
        .unwrap();
    serve_catalog(stream, &tls, true).await;
}

async fn read_request(mut reader: impl AsyncBufRead + Unpin) -> String {
    let mut request = String::new();
    assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
    let mut header = String::new();
    loop {
        assert_ne!(reader.read_line(&mut header).await.unwrap(), 0);
        if header == "\r\n" {
            return request;
        }
        header.clear();
    }
}
