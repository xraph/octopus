//! End-to-end proof that the listener actually serves HTTP/3 over QUIC.
//!
//! Binding a UDP socket is not the same as speaking HTTP/3. This drives a real
//! `h3` client against the listener: QUIC handshake, request (with a streamed
//! body), response headers, and a streamed response body.

use bytes::{Buf, Bytes};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use octopus_config::types::Http3Config;
use octopus_core::Result;
use octopus_http3::{H3Handler, Http3Listener};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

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

/// Echoes the request path back, so the test proves the request survived the
/// QUIC/HTTP3 round trip rather than merely that something responded.
struct EchoPathHandler;

#[async_trait::async_trait]
impl H3Handler for EchoPathHandler {
    type Body = Full<Bytes>;

    async fn handle<B>(&self, req: Request<B>) -> Result<Response<Self::Body>>
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: std::fmt::Display,
    {
        let version = req.version();
        let body = format!("{} {:?}", req.uri().path(), version);
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header("x-served-by", "octopus-http3")
            .body(Full::new(Bytes::from(body)))
            .unwrap())
    }
}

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

#[tokio::test]
async fn serves_a_request_over_quic() {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let tls =
        octopus_tls::build_quic_server_config_from_pem(TEST_CERT.as_bytes(), TEST_KEY.as_bytes())
            .unwrap();

    let listener =
        Http3Listener::bind("127.0.0.1:0".parse().unwrap(), tls, &Http3Config::default()).unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(listener.serve(Arc::new(EchoPathHandler)));

    // --- client side ---
    let endpoint = client_endpoint();
    let conn = endpoint
        .connect(addr, "localhost")
        .unwrap()
        .await
        .expect("QUIC handshake with the listener should succeed");

    let (mut driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .expect("HTTP/3 handshake should succeed");

    let drive = tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });

    let req = Request::builder()
        .method("GET")
        .uri("https://localhost/hello")
        .body(())
        .unwrap();

    let mut stream = send_request.send_request(req).await.unwrap();
    stream.finish().await.unwrap();

    let resp = stream.recv_response().await.expect("a response");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("x-served-by").unwrap(), "octopus-http3");

    let mut body = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await.unwrap() {
        while chunk.has_remaining() {
            let n = {
                let c = chunk.chunk();
                body.extend_from_slice(c);
                c.len()
            };
            chunk.advance(n);
        }
    }

    assert_eq!(
        String::from_utf8(body).unwrap(),
        "/hello HTTP/3.0",
        "the path must survive the round trip and the handler must see HTTP/3"
    );

    drop(send_request);
    let _ = drive.await;
}

/// Reads the request body frame by frame and reports what it saw:
/// `"<exact size hint before reading> <frames> <bytes>"`, or `"error: ..."`
/// when the body fails.
struct BodyReport;

#[async_trait::async_trait]
impl H3Handler for BodyReport {
    type Body = Full<Bytes>;

    async fn handle<B>(&self, req: Request<B>) -> Result<Response<Self::Body>>
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: std::fmt::Display,
    {
        let body = req.into_body();
        let hint = body.size_hint().exact();
        let mut body = std::pin::pin!(body);
        let (mut frames, mut bytes) = (0u64, 0u64);
        let report = loop {
            match body.frame().await {
                None => break format!("{hint:?} {frames} {bytes}"),
                Some(Err(e)) => break format!("error: {e}"),
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        frames += 1;
                        bytes += data.len() as u64;
                    }
                }
            }
        };
        Ok(Response::new(Full::new(Bytes::from(report))))
    }
}

/// Bind a listener serving `handler` on an ephemeral port.
fn start<H: H3Handler>(handler: H) -> SocketAddr
where
    <H::Body as http_body::Body>::Error: Send,
{
    let _ = rustls::crypto::ring::default_provider().install_default();
    let tls =
        octopus_tls::build_quic_server_config_from_pem(TEST_CERT.as_bytes(), TEST_KEY.as_bytes())
            .unwrap();
    let listener =
        Http3Listener::bind("127.0.0.1:0".parse().unwrap(), tls, &Http3Config::default()).unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(listener.serve(Arc::new(handler)));
    addr
}

/// Send a POST with `chunks` DATA frames of `chunk` bytes each (and the given
/// `content-length`, if any); return the status and response body as text.
async fn post(
    addr: SocketAddr,
    chunks: usize,
    chunk: usize,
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
    for _ in 0..chunks {
        stream
            .send_data(Bytes::from(vec![b'h'; chunk]))
            .await
            .unwrap();
    }
    stream.finish().await.unwrap();

    let resp = stream.recv_response().await.expect("a response");
    let mut body = Vec::new();
    while let Some(mut data) = stream.recv_data().await.unwrap() {
        while data.has_remaining() {
            let c = data.chunk();
            body.extend_from_slice(c);
            let n = c.len();
            data.advance(n);
        }
    }
    drop(send_request);
    let _ = drive.await;
    (resp.status(), String::from_utf8(body).unwrap())
}

/// The handler gets the body as a stream of frames, not one collected blob,
/// and the declared Content-Length is its exact size hint.
#[tokio::test]
async fn request_body_is_streamed_to_the_handler() {
    let addr = start(BodyReport);

    let (status, report) = post(addr, 64, 16 * 1024, Some(64 * 16 * 1024)).await;
    assert_eq!(status, StatusCode::OK);
    let parts: Vec<&str> = report.split(' ').collect();
    assert_eq!(parts[0], format!("Some({})", 64 * 16 * 1024), "{report}");
    assert!(
        parts[1].parse::<u64>().unwrap() > 1,
        "more than one frame: {report}"
    );
    assert_eq!(parts[2], (64 * 16 * 1024).to_string(), "{report}");

    // Without Content-Length the length is unknown up front.
    let (_, report) = post(addr, 4, 1024, None).await;
    assert!(report.starts_with("None "), "{report}");
    assert!(report.ends_with(" 4096"), "{report}");
}

/// A body that does not match its Content-Length is malformed: the handler
/// sees an error rather than a silently short or long body.
#[tokio::test]
async fn a_body_longer_or_shorter_than_its_content_length_is_an_error() {
    let addr = start(BodyReport);

    let (_, report) = post(addr, 2, 1024, Some(1024)).await;
    assert!(
        report.starts_with("error: ") && report.contains("more than"),
        "{report}"
    );

    let (_, report) = post(addr, 1, 1024, Some(4096)).await;
    assert!(
        report.starts_with("error: ") && report.contains("declared 4096"),
        "{report}"
    );
}

/// A Content-Length that is not a number is answered 400 without calling the
/// handler.
#[tokio::test]
async fn a_non_numeric_content_length_is_rejected() {
    let addr = start(BodyReport);
    let endpoint = client_endpoint();
    let conn = endpoint.connect(addr, "localhost").unwrap().await.unwrap();
    let (mut driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();
    let drive = tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
    let req = Request::builder()
        .method("POST")
        .uri("https://localhost/upload")
        .header(http::header::CONTENT_LENGTH, "lots")
        .body(())
        .unwrap();
    let mut stream = send_request.send_request(req).await.unwrap();
    stream.finish().await.unwrap();
    let resp = stream.recv_response().await.expect("a response");
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    drop(send_request);
    let _ = drive.await;
}

/// Reads the whole request body and reports its bytes and any trailers:
/// `"<bytes> <x-checksum trailer or ->"`.
struct TrailerReport;

#[async_trait::async_trait]
impl H3Handler for TrailerReport {
    type Body = Full<Bytes>;

    async fn handle<B>(&self, req: Request<B>) -> Result<Response<Self::Body>>
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: std::fmt::Display,
    {
        let collected = match req.into_body().collect().await {
            Ok(c) => c,
            Err(e) => return Ok(Response::new(Full::new(Bytes::from(format!("error: {e}"))))),
        };
        let trailer = collected
            .trailers()
            .and_then(|t| t.get("x-checksum"))
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-")
            .to_string();
        let bytes = collected.to_bytes().len();
        Ok(Response::new(Full::new(Bytes::from(format!(
            "{bytes} {trailer}"
        )))))
    }
}

/// Trailers the client sends after the body reach the handler as a final
/// trailers frame, with and without a Content-Length.
#[tokio::test]
async fn request_trailers_reach_the_handler() {
    let addr = start(TrailerReport);
    for content_length in [true, false] {
        let endpoint = client_endpoint();
        let conn = endpoint.connect(addr, "localhost").unwrap().await.unwrap();
        let (mut driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
            .await
            .unwrap();
        let drive =
            tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
        let mut req = Request::builder()
            .method("POST")
            .uri("https://localhost/upload")
            .header(http::header::TRAILER, "x-checksum");
        if content_length {
            req = req.header(http::header::CONTENT_LENGTH, 5);
        }
        let mut stream = send_request
            .send_request(req.body(()).unwrap())
            .await
            .unwrap();
        stream
            .send_data(Bytes::from_static(b"hello"))
            .await
            .unwrap();
        let mut trailers = http::HeaderMap::new();
        trailers.insert("x-checksum", http::HeaderValue::from_static("c0ffee"));
        stream.send_trailers(trailers).await.unwrap();
        stream.finish().await.unwrap();
        let resp = tokio::time::timeout(std::time::Duration::from_secs(5), stream.recv_response())
            .await
            .expect("a response within 5s")
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = Vec::new();
        while let Some(mut chunk) = stream.recv_data().await.unwrap() {
            while chunk.has_remaining() {
                let c = chunk.chunk();
                body.extend_from_slice(c);
                let n = c.len();
                chunk.advance(n);
            }
        }
        assert_eq!(
            String::from_utf8(body).unwrap(),
            "5 c0ffee",
            "content_length={content_length}"
        );
        drop(send_request);
        let _ = drive.await;
    }
}

/// Reads one body frame, then starts reading the next (which stays pending,
/// as the client sends no more) and drops the body mid-read.
struct DropMidRead;

#[async_trait::async_trait]
impl H3Handler for DropMidRead {
    type Body = Full<Bytes>;

    async fn handle<B>(&self, req: Request<B>) -> Result<Response<Self::Body>>
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: std::fmt::Display,
    {
        let mut body = std::pin::pin!(req.into_body());
        let _ = body.frame().await;
        let pending =
            tokio::time::timeout(std::time::Duration::from_millis(100), body.frame()).await;
        assert!(pending.is_err(), "the second read is still pending");
        Ok(Response::new(Full::new(Bytes::from_static(b"dropped"))))
    }
}

/// Dropping a request body while a read on it is in flight (a timeout, an
/// early answer) must not panic: the handler's response still goes out.
#[tokio::test]
async fn a_body_dropped_mid_read_does_not_panic() {
    let addr = start(DropMidRead);
    let endpoint = client_endpoint();
    let conn = endpoint.connect(addr, "localhost").unwrap().await.unwrap();
    let (mut driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();
    let drive = tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
    let req = Request::builder()
        .method("POST")
        .uri("https://localhost/upload")
        .body(())
        .unwrap();
    let mut stream = send_request.send_request(req).await.unwrap();
    stream
        .send_data(Bytes::from_static(b"first"))
        .await
        .unwrap();
    // No more data and no finish: the gateway's next read stays pending.
    let resp = tokio::time::timeout(std::time::Duration::from_secs(5), stream.recv_response())
        .await
        .expect("a response within 5s")
        .expect("the response, not a stream error");
    assert_eq!(resp.status(), StatusCode::OK);
    drop(send_request);
    let _ = drive.await;
}

/// Answers with one data frame, then keeps the body open and silent. The
/// counter holds the number of bodies not yet dropped.
struct SilentStream(Arc<AtomicUsize>);

struct OpenBody(Arc<AtomicUsize>);

impl Drop for OpenBody {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl H3Handler for SilentStream {
    type Body = http_body_util::combinators::UnsyncBoxBody<Bytes, std::convert::Infallible>;

    async fn handle<B>(&self, _req: Request<B>) -> Result<Response<Self::Body>>
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: std::fmt::Display,
    {
        self.0.fetch_add(1, Ordering::SeqCst);
        let open = OpenBody(Arc::clone(&self.0));
        let frames = futures::stream::unfold((true, open), |(first, open)| async move {
            if !first {
                std::future::pending::<()>().await;
            }
            let frame = http_body::Frame::data(Bytes::from_static(b"one"));
            Some((Ok(frame), (false, open)))
        });
        Ok(Response::new(
            http_body_util::StreamBody::new(frames).boxed_unsync(),
        ))
    }
}

/// A response body still open when the client's connection goes away is
/// dropped, even if it has nothing to send at the time.
#[tokio::test]
async fn a_silent_response_body_is_dropped_when_the_client_disconnects() {
    let open = Arc::new(AtomicUsize::new(0));
    let addr = start(SilentStream(Arc::clone(&open)));

    let endpoint = client_endpoint();
    let conn = endpoint.connect(addr, "localhost").unwrap().await.unwrap();
    let (_driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn.clone()))
        .await
        .unwrap();
    let req = Request::get("https://localhost/events").body(()).unwrap();
    let mut stream = send_request.send_request(req).await.unwrap();
    stream.finish().await.unwrap();
    stream.recv_response().await.expect("a response");
    assert!(stream.recv_data().await.unwrap().is_some());
    assert_eq!(open.load(Ordering::SeqCst), 1);

    conn.close(0u32.into(), b"gone");
    for _ in 0..150 {
        if open.load(Ordering::SeqCst) == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the response body is still held after the client disconnected");
}
