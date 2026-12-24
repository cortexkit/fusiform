use std::{path::Path, process::Command, sync::Arc, time::Duration};

use rcgen::{BasicConstraints, Certificate, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use rustls::{pki_types::PrivatePkcs8KeyDer, ServerConfig};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};
use tokio_rustls::TlsAcceptor;

use super::{FileKind, Progress, ReleaseKeys, StorePoller, Url, HEAD_PATH};

const TEST_ROOTS: &str = "FUSIFORM_TEST_TLS_ROOTS";

#[tokio::test]
async fn catalog_tls_uses_computer_roots() {
    if let Some(roots) = std::env::var_os(TEST_ROOTS) {
        timeout(Duration::from_secs(10), check_downloads(Path::new(&roots)))
            .await
            .expect("local download did not finish");
        return;
    }

    // The certificate cache and environment belong to the whole process. Use
    // a child so the override avoids reading the real trust store without
    // affecting any other test.
    let folder = tempfile::tempdir().unwrap();
    let roots = folder.path().join("roots.pem");
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let proxy = tokio::spawn(refuse_connect(proxy));
    let output = tokio::task::spawn_blocking(move || {
        let (_, module) = module_path!().split_once("::").unwrap();
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("{module}::catalog_tls_uses_computer_roots"),
            ])
            .env(TEST_ROOTS, &roots)
            .env("SSL_CERT_FILE", &roots)
            .env_remove("SSL_CERT_DIR")
            .env("HTTPS_PROXY", proxy_url)
            .env("NO_PROXY", "127.0.0.1")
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
    proxy.await.unwrap();
}

async fn check_downloads(roots: &Path) {
    let (company, issuer) = authority("Test company CA");
    std::fs::write(roots, company.pem()).unwrap();
    let (_, stranger) = authority("Untrusted test CA");
    let refused = local_download(&stranger, false).await.unwrap_err();
    assert!(
        refused.starts_with("The certificate of 127.0.0.1 isn't trusted by this computer."),
        "{refused}"
    );
    assert!(!cortexkit_tls::used_computer_list());

    assert_eq!(local_download(&issuer, true).await.unwrap(), b"catalog");
    assert!(cortexkit_tls::used_computer_list());

    let url = Url::parse("https://models.example/").unwrap();
    let refused = download(url).await.unwrap_err();
    assert!(
        refused.starts_with("The proxy refused the connection to models.example."),
        "{refused}"
    );
}

fn authority(name: &str) -> (Certificate, Issuer<'static, KeyPair>) {
    let mut params = CertificateParams::new(vec![]).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, name);
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    (cert, Issuer::new(params, key))
}

async fn local_download(issuer: &Issuer<'_, KeyPair>, trusted: bool) -> Result<Vec<u8>, String> {
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["127.0.0.1".into()])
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

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("https://{}/", server.local_addr().unwrap())).unwrap();
    let task = tokio::spawn(async move {
        let (socket, _) = server.accept().await.unwrap();
        let stream = TlsAcceptor::from(Arc::new(config)).accept(socket).await;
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
    });
    let result = download(url).await;
    task.await.unwrap();
    result
}

async fn download(url: Url) -> Result<Vec<u8>, String> {
    let poller = StorePoller::new(url, ReleaseKeys::new()).unwrap();
    let progress: Progress = Arc::new(|_| {});
    poller
        .download(HEAD_PATH, FileKind::Head)
        .await?
        .bytes(&progress)
        .await
}

async fn refuse_connect(proxy: TcpListener) {
    let (mut stream, _) = proxy.accept().await.unwrap();
    let request = read_request(BufReader::new(&mut stream)).await;
    assert_eq!(request, "CONNECT models.example:443 HTTP/1.1\r\n");
    stream
        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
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
