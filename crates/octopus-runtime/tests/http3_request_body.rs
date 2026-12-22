//! HTTP/3 request bodies go through the same limits and streaming as TCP
//! ones: a real gateway (TLS + HTTP/3, from YAML) in front of the mock
//! upstream in `support`, driven by an `h3` client over QUIC.

mod support;

use bytes::Buf;
use http::{Request, StatusCode};
use std::net::SocketAddr;
use std::sync::Arc;
use support::{chunk, fingerprint, spawn_upstream, Gateway, CHUNK};

const TEST_CERT: &str = "-----BEGIN CERTIFICATE-----
MIIBqTCCAVCgAwIBAgIUdXZJNtio8+gPkOsw2TsTczF8LiAwCgYIKoZIzj0EAwIw
GDEWMBQGA1UEAwwNb2N0b3B1cy5sb2NhbDAeFw0yNjA1MzAxOTAxMDBaFw0zNjA1
MjcxOTAxMDBaMBgxFjAUBgNVBAMMDW9jdG9wdXMubG9jYWwwWTATBgcqhkjOPQIB
BggqhkjOPQMBBwNCAARg9r23sThOLJ0CVVqTeLLbkQSbl/fAMZJwLhzCrGHJXk0e
xP7K73agVp3RiDz7w/rmMBCmhSCppD+vpl7vMnZ9o3gwdjAdBgNVHQ4EFgQU4Lgf
Lbz635DVurCsZ3dWSqQ2eJAwHwYDVR0jBBgwFoAU4LgfLbz635DVurCsZ3dWSqQ2
eJAwDwYDVR0TAQH/BAUwAwEB/zAjBgNVHREEHDAagg1vY3RvcHVzLmxvY2Fsggls
b2NhbGhvc3QwCgYIKoZIzj0EAwIDRwAwRAIgZo1rDiv07r7Sc8bMkOb/WVCmL6m8
AbWTroKXTQjea7oCIFC3gsegwlyDazwLWcXPoq/9orb8RokhQlRjTtmCzW6P
-----END CERTIFICATE-----
";

const TEST_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgdWBkKWLdsDaJ1ERt
VsIFX7+uAgAU2d0mbk+Hls1GCeKhRANCAARg9r23sThOLJ0CVVqTeLLbkQSbl/fA
MZJwLhzCrGHJXk0exP7K73agVp3RiDz7w/rmMBCmhSCppD+vpl7vMnZ9
-----END PRIVATE KEY-----
";

/// Test-only certificate verifier that accepts the fixture certificate.
///
/// The shared test cert is self-signed with `CA:TRUE`, which rustls refuses to
/// accept as an end-entity certificate. Chain validation is not what this test
/// is exercising — the QUIC and HTTP/3 layers are — so verification is skipped
/// here the same way quinn's own examples do it.
#[derive(Debug)]
struct AcceptFixtureCert(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for AcceptFixtureCert {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn client_endpoint() -> quinn::Endpoint {
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let mut crypto =
        rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptFixtureCert(provider)))
            .with_no_client_auth();
    crypto.alpn_protocols = vec![b"h3".to_vec()];

    let client_config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(crypto).unwrap(),
    ));

    let mut endpoint =
        quinn::Endpoint::client("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
    endpoint.set_default_client_config(client_config);
    endpoint
}

/// Held for the whole of each test in this file. `free_udp_port` releases
/// its port before the gateway binds it, so two gateways starting at once can
/// be handed the same port; the second then serves TCP only and its client
/// reaches the first. Running the tests one at a time rules that out.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A free UDP port for the gateway's HTTP/3 listener.
fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A gateway with TLS and HTTP/3 on, `max_body_size` 2 MiB and a 64 KiB
/// buffer threshold, routing `POST /upload` to `upstream`. Returns the
/// gateway, its QUIC address, and the temp dir holding the certificate.
async fn start_gateway(upstream: SocketAddr) -> (Gateway, SocketAddr, tempfile::TempDir) {
    start_gateway_draining(upstream, "1s").await
}

/// [`start_gateway`] with a `shutdown_timeout` other than one second.
async fn start_gateway_draining(
    upstream: SocketAddr,
    shutdown_timeout: &str,
) -> (Gateway, SocketAddr, tempfile::TempDir) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("cert.pem");
    let key = dir.path().join("key.pem");
    std::fs::write(&cert, TEST_CERT).unwrap();
    std::fs::write(&key, TEST_KEY).unwrap();
    let port = free_udp_port();
    let extra = format!(
        "  max_body_size: 2097152\n  request_buffer_size: 65536\n  tls:\n    cert_file: \"{}\"\n    key_file: \"{}\"\n  http3:\n    enabled: true\n    port: {port}",
        cert.display(),
        key.display()
    );
    let gw = Gateway::start_draining(
        upstream,
        shutdown_timeout,
        &extra,
        "  - {path: /upload, upstream: up, methods: [POST]}",
    )
    .await;
    let quic: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    (gw, quic, dir)
}

/// POST `chunks` generated chunks over HTTP/3, with `content_length` if
/// given. Sending stops quietly if the gateway tells the client to stop.
async fn upload(
    addr: SocketAddr,
    chunks: usize,
    content_length: Option<u64>,
) -> (StatusCode, String) {
    let endpoint = client_endpoint();
    let conn = endpoint.connect(addr, "localhost").unwrap().await.unwrap();
    let (mut driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();
    let drive = tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });

    let mut req = Request::builder()
        .method("POST")
        .uri("https://localhost/upload");
    if let Some(len) = content_length {
        req = req.header(http::header::CONTENT_LENGTH, len);
    }
    let mut stream = send_request
        .send_request(req.body(()).unwrap())
        .await
        .unwrap();
    let mut sent_all = true;
    for n in 0..chunks {
        if stream.send_data(chunk(n)).await.is_err() {
            sent_all = false;
            break;
        }
    }
    if sent_all {
        let _ = stream.finish().await;
    }

    let resp = stream.recv_response().await.expect("a response");
    let mut body = Vec::new();
    while let Ok(Some(mut data)) = stream.recv_data().await {
        while data.has_remaining() {
            let c = data.chunk();
            body.extend_from_slice(c);
            let n = c.len();
            data.advance(n);
        }
    }
    drop(send_request);
    let _ = drive.await;
    (resp.status(), String::from_utf8_lossy(&body).into_owned())
}

/// A body larger than the buffer threshold is streamed through to the
/// upstream, every byte intact, with and without Content-Length.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http3_upload_is_streamed_to_the_upstream() {
    let _serial = SERIAL.lock().await;
    let upstream = spawn_upstream().await;
    let (gw, quic, _dir) = start_gateway(upstream.addr()).await;
    let chunks = 24; // 1.5 MiB, under the 2 MiB limit
    let total = (chunks * CHUNK) as u64;

    for declared in [Some(total), None] {
        let (status, body) = upload(quic, chunks, declared).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, format!("{total} {}", fingerprint(chunks)));
    }
    assert_eq!(upstream.completed(), 2);
    gw.stop().await;
}

/// A declared body over `max_body_size` is rejected before anything is
/// forwarded; one without Content-Length is cut off once it passes the limit.
/// Either way the gateway answers 413 and holds no more than the limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversize_http3_upload_is_rejected() {
    let _serial = SERIAL.lock().await;
    let upstream = spawn_upstream().await;
    let (gw, quic, _dir) = start_gateway(upstream.addr()).await;
    let chunks = 64; // 4 MiB, over the 2 MiB limit

    let (status, _) = upload(quic, chunks, Some((chunks * CHUNK) as u64)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        upstream.hits(),
        0,
        "nothing forwarded for a declared oversize body"
    );

    let (status, _) = upload(quic, chunks, None).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        upstream.completed(),
        0,
        "the upstream never got a whole body"
    );
    gw.stop().await;
}

/// POST `body` over HTTP/3 with a `Trailer` header declaring `x-checksum`,
/// then send that trailer after the body.
async fn upload_with_trailer(addr: SocketAddr, body: &[u8], content_length: bool) -> StatusCode {
    let endpoint = client_endpoint();
    let conn = endpoint.connect(addr, "localhost").unwrap().await.unwrap();
    let (mut driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();
    let drive = tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });

    let mut req = Request::builder()
        .method("POST")
        .uri("https://localhost/upload")
        .header(http::header::TRAILER, "x-checksum");
    if content_length {
        req = req.header(http::header::CONTENT_LENGTH, body.len());
    }
    let mut stream = send_request
        .send_request(req.body(()).unwrap())
        .await
        .unwrap();
    stream
        .send_data(bytes::Bytes::copy_from_slice(body))
        .await
        .unwrap();
    let mut trailers = http::HeaderMap::new();
    trailers.insert("x-checksum", http::HeaderValue::from_static("c0ffee"));
    stream.send_trailers(trailers).await.unwrap();
    stream.finish().await.unwrap();

    let resp = stream.recv_response().await.expect("a response");
    while let Ok(Some(_)) = stream.recv_data().await {}
    drop(send_request);
    let _ = drive.await;
    resp.status()
}

/// Request trailers sent over HTTP/3 reach the upstream, with or without a
/// Content-Length. A small declared body is streamed rather than buffered so
/// its trailers survive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http3_request_trailers_reach_the_upstream() {
    let _serial = SERIAL.lock().await;
    let upstream = spawn_upstream().await;
    let (gw, quic, _dir) = start_gateway(upstream.addr()).await;

    for content_length in [true, false] {
        *upstream.last_trailers.lock().unwrap() = None;
        let status = upload_with_trailer(quic, b"sixteen byte msg", content_length).await;
        assert_eq!(status, StatusCode::OK, "content_length={content_length}");
        let trailers = upstream.last_trailers().unwrap_or_else(|| {
            panic!("upstream got no trailers (content_length={content_length})")
        });
        assert_eq!(trailers.get("x-checksum").unwrap(), "c0ffee");
    }
    gw.stop().await;
}

/// An HTTP/3 connection a client keeps open after its request does not hold
/// the gateway for the whole `shutdown_timeout`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_http3_connection_does_not_hold_up_a_shutdown() {
    let _serial = SERIAL.lock().await;
    let upstream = spawn_upstream().await;
    let (gw, quic, _dir) = start_gateway_draining(upstream.addr(), "20s").await;
    let endpoint = client_endpoint();
    let conn = endpoint.connect(quic, "localhost").unwrap().await.unwrap();
    let (_driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();
    let req = Request::post("https://localhost/upload").body(()).unwrap();
    let mut stream = send_request.send_request(req).await.unwrap();
    stream.finish().await.unwrap();
    let resp = stream.recv_response().await.expect("a response");
    assert_eq!(resp.status(), StatusCode::OK);
    while let Ok(Some(_)) = stream.recv_data().await {}

    gw.begin_shutdown();
    gw.stopped(std::time::Duration::from_secs(3)).await;
}
