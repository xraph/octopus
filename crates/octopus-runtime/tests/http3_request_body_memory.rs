//! An HTTP/3 upload far larger than the gateway could afford to hold streams
//! through it with bounded memory.
//!
//! The gateway, the mock upstream and the `h3` client all run in this
//! process, and a counting global allocator records the peak of live heap
//! bytes. The body is generated chunk by chunk and drained by the upstream,
//! so if any hop buffered it the peak would be at least its size. This file
//! holds a single test so no other test's allocations are counted.

mod support;

use bytes::Buf;
use http::{Request, StatusCode};
use std::alloc::{GlobalAlloc, Layout, System};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use support::{chunk, fingerprint, spawn_upstream, Gateway, CHUNK};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: defers every operation to `System`, only counting sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            if new_size >= layout.size() {
                let live = LIVE.fetch_add(new_size - layout.size(), Ordering::Relaxed) + new_size
                    - layout.size();
                PEAK.fetch_max(live, Ordering::Relaxed);
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const MIB: usize = 1024 * 1024;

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
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("cert.pem");
    let key = dir.path().join("key.pem");
    std::fs::write(&cert, TEST_CERT).unwrap();
    std::fs::write(&key, TEST_KEY).unwrap();
    let port = free_udp_port();
    let extra = format!(
        "  max_body_size: 5368709120\n  request_timeout: 300s\n  request_buffer_size: 65536\n  tls:\n    cert_file: \"{}\"\n    key_file: \"{}\"\n  http3:\n    enabled: true\n    port: {port}",
        cert.display(),
        key.display()
    );
    let gw = Gateway::start(
        upstream,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_http3_upload_streams_with_bounded_memory() {
    let upstream = spawn_upstream().await;
    let (gw, quic, _dir) = start_gateway(upstream.addr()).await;

    let chunks = 512 * MIB / CHUNK; // 512 MiB
    let total = (chunks * CHUNK) as u64;

    let baseline = LIVE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);

    let started = std::time::Instant::now();
    let (status, body) = upload(quic, chunks, Some(total)).await;
    let elapsed = started.elapsed();

    let peak_growth = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);
    eprintln!(
        "streamed {} MiB over HTTP/3 in {elapsed:.1?}; peak heap growth {:.1} MiB",
        total / MIB as u64,
        peak_growth as f64 / MIB as f64
    );

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, format!("{total} {}", fingerprint(chunks)));
    assert_eq!(upstream.last(), Some((total, fingerprint(chunks))));

    // Buffering anywhere would cost at least the body (512 MiB). Streaming
    // costs transport buffers: QUIC flow-control windows on the client and
    // gateway, and the TCP hop to the upstream.
    assert!(
        peak_growth < 32 * MIB,
        "peak heap grew {:.1} MiB while streaming a {} MiB body",
        peak_growth as f64 / MIB as f64,
        total / MIB as u64
    );

    gw.stop().await;
}
