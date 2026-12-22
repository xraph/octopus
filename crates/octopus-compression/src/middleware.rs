//! Compression middleware implementation

use crate::compressor::{CompressionAlgorithm, Compressor};
use crate::config::CompressionConfig;
use async_trait::async_trait;
use http::{HeaderValue, Request, Response, StatusCode};
use http_body_util::BodyExt;
use octopus_core::middleware::{Body, LiveBody, Middleware, Next};
use octopus_core::Result;
use std::sync::Arc;
use tracing::{debug, warn};

/// Compression middleware
#[derive(Debug)]
pub struct CompressionMiddleware {
    config: Arc<CompressionConfig>,
}

impl CompressionMiddleware {
    /// Create a new compression middleware
    pub fn new(config: CompressionConfig) -> Self {
        Self {
            config: Arc::new(config),
        }
    }
}

#[async_trait]
impl Middleware for CompressionMiddleware {
    /// Compresses responses only and never reads the request body, so uploads can stream through.
    fn needs_request_body(&self, _parts: &http::request::Parts) -> bool {
        false
    }

    /// Needs the body only of a response it will compress: the client accepts
    /// a configured encoding and the response is a successful, compressible,
    /// not-yet-encoded one. Everything else (downloads of binary content,
    /// clients that ask for no encoding) streams through.
    fn needs_response_body(
        &self,
        req: &http::request::Parts,
        resp: &http::response::Parts,
    ) -> bool {
        self.config.enabled
            && Compressor::negotiate_algorithm(
                req.headers
                    .get(http::header::ACCEPT_ENCODING)
                    .and_then(|v| v.to_str().ok()),
                &self.config.algorithms,
            )
            .is_some()
            && should_compress_head(resp.status, &resp.headers, &self.config)
    }

    async fn call(&self, req: Request<Body>, next: Next) -> Result<Response<Body>> {
        if !self.config.enabled {
            return next.run(req).await;
        }

        // Get Accept-Encoding header
        let accept_encoding = req
            .headers()
            .get(http::header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok());

        // Negotiate compression algorithm
        let algorithm = Compressor::negotiate_algorithm(accept_encoding, &self.config.algorithms);

        // If no algorithm is negotiated, pass through
        let Some(algo) = algorithm else {
            return next.run(req).await;
        };

        // Process the request
        let response = next.run(req).await?;

        // An event stream or gRPC response is not here to compress
        if response.extensions().get::<LiveBody>().is_some() {
            return Ok(response);
        }

        // Check if response should be compressed
        if !should_compress_response(&response, &self.config) {
            return Ok(response);
        }

        // Compress the response
        match compress_response(response, algo, self.config.level).await {
            Ok(compressed) => {
                debug!(
                    algorithm = algo.encoding_name(),
                    "Response compressed successfully"
                );
                Ok(compressed)
            }
            Err(e) => {
                warn!(error = %e, "Failed to compress response, returning uncompressed");
                // On compression error, we should return the original uncompressed response
                // But we've already consumed it, so return an error response
                let mut response = Response::new(Body::from("Compression error"));
                *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                Ok(response)
            }
        }
    }
}

/// Check if response should be compressed
fn should_compress_response(response: &Response<Body>, config: &CompressionConfig) -> bool {
    should_compress_head(response.status(), response.headers(), config)
}

/// [`should_compress_response`] on a response head.
fn should_compress_head(
    status: StatusCode,
    headers: &http::HeaderMap,
    config: &CompressionConfig,
) -> bool {
    // Don't compress if already encoded
    if headers.contains_key(http::header::CONTENT_ENCODING) {
        return false;
    }

    // Check content type
    if let Some(content_type) = headers.get(http::header::CONTENT_TYPE) {
        if let Ok(ct) = content_type.to_str() {
            if !config.is_compressible_content_type(ct) {
                return false;
            }
        }
    }

    // Check status code (only compress successful responses)
    status.is_success()
}

/// Compress response body
async fn compress_response(
    response: Response<Body>,
    algorithm: CompressionAlgorithm,
    level: u32,
) -> Result<Response<Body>> {
    let (mut parts, body) = response.into_parts();

    // Collect the body
    let body_bytes = body
        .collect()
        .await
        .map_err(|e| octopus_core::Error::Internal(format!("Failed to read body: {e}")))?
        .to_bytes();

    // Check if body is large enough to compress
    let original_size = body_bytes.len();

    // Compress the body
    let compressed = Compressor::compress(&body_bytes, algorithm, level)
        .map_err(|e| octopus_core::Error::Internal(format!("Compression failed: {e}")))?;

    let compressed_size = compressed.len();

    // Only use compressed version if it's actually smaller
    let (final_body, encoding) = if compressed_size < original_size {
        (compressed, Some(algorithm.encoding_name()))
    } else {
        debug!("Compressed size not smaller, using original");
        (body_bytes, None)
    };

    // Update headers
    if let Some(encoding) = encoding {
        parts.headers.insert(
            http::header::CONTENT_ENCODING,
            HeaderValue::from_static(encoding),
        );
    }

    parts.headers.insert(
        http::header::CONTENT_LENGTH,
        HeaderValue::from_str(&final_body.len().to_string())
            .map_err(|e| octopus_core::Error::Internal(format!("Invalid content length: {e}")))?,
    );

    // Remove transfer-encoding if present (we're setting content-length)
    parts.headers.remove(http::header::TRANSFER_ENCODING);

    let response = Response::from_parts(parts, Body::from(final_body));
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http::header::{ACCEPT_ENCODING, CONTENT_TYPE};

    fn heads(
        accept_encoding: Option<&str>,
        status: u16,
        response_headers: &[(&str, &str)],
    ) -> (http::request::Parts, http::response::Parts) {
        let mut req = http::Request::builder().uri("/");
        if let Some(ae) = accept_encoding {
            req = req.header(http::header::ACCEPT_ENCODING, ae);
        }
        let (req, ()) = req.body(()).unwrap().into_parts();
        let mut resp = http::Response::builder().status(status);
        for (name, value) in response_headers {
            resp = resp.header(*name, *value);
        }
        let (resp, ()) = resp.body(()).unwrap().into_parts();
        (req, resp)
    }

    /// The body is needed exactly when `call` would compress it.
    #[test]
    fn needs_the_response_body_only_to_compress_it() {
        let mw = CompressionMiddleware::new(CompressionConfig::default());
        let json = [("content-type", "application/json")];
        let needs = |ae, status, headers: &[(&str, &str)]| {
            let (req, resp) = heads(ae, status, headers);
            mw.needs_response_body(&req, &resp)
        };
        assert!(needs(Some("gzip"), 200, &json));
        // Binary content, no accepted encoding, already encoded, an error
        // status: passed through untouched, so streamed.
        assert!(!needs(
            Some("gzip"),
            200,
            &[("content-type", "application/octet-stream")]
        ));
        assert!(!needs(None, 200, &json));
        assert!(!needs(Some("identity"), 200, &json));
        assert!(!needs(
            Some("gzip"),
            200,
            &[
                ("content-type", "application/json"),
                ("content-encoding", "br")
            ]
        ));
        assert!(!needs(Some("gzip"), 500, &json));

        let off = CompressionMiddleware::new(CompressionConfig {
            enabled: false,
            ..Default::default()
        });
        let (req, resp) = heads(Some("gzip"), 200, &json);
        assert!(!off.needs_response_body(&req, &resp));
    }

    #[tokio::test]
    async fn test_middleware_disabled() {
        let config = CompressionConfig {
            enabled: false,
            ..Default::default()
        };
        let middleware = CompressionMiddleware::new(config);

        let req = Request::builder()
            .header(ACCEPT_ENCODING, "gzip")
            .body(Body::from(Bytes::new()))
            .unwrap();

        let stack: Arc<[Arc<dyn Middleware>]> = Arc::new([]);
        let next = Next::with_handler(
            stack,
            Box::new(|_req| Box::pin(async { Ok(Response::new(Body::from("test"))) })),
        );

        let result = middleware.call(req, next).await.unwrap();
        assert!(!result
            .headers()
            .contains_key(http::header::CONTENT_ENCODING));
    }

    #[tokio::test]
    async fn test_no_accept_encoding() {
        let config = CompressionConfig::default();
        let middleware = CompressionMiddleware::new(config);

        let req = Request::builder().body(Body::from(Bytes::new())).unwrap();

        let stack: Arc<[Arc<dyn Middleware>]> = Arc::new([]);
        let next = Next::with_handler(
            stack,
            Box::new(|_req| Box::pin(async { Ok(Response::new(Body::from("test"))) })),
        );

        let result = middleware.call(req, next).await.unwrap();
        assert!(!result
            .headers()
            .contains_key(http::header::CONTENT_ENCODING));
    }

    #[tokio::test]
    async fn test_should_compress_response() {
        let config = CompressionConfig::default();

        // Should compress JSON
        let response = Response::builder()
            .header(CONTENT_TYPE, "application/json")
            .status(200)
            .body(Body::from(Bytes::new()))
            .unwrap();
        assert!(should_compress_response(&response, &config));

        // Should not compress image
        let response = Response::builder()
            .header(CONTENT_TYPE, "image/png")
            .status(200)
            .body(Body::from(Bytes::new()))
            .unwrap();
        assert!(!should_compress_response(&response, &config));

        // Should not compress error responses
        let response = Response::builder()
            .header(CONTENT_TYPE, "application/json")
            .status(500)
            .body(Body::from(Bytes::new()))
            .unwrap();
        assert!(!should_compress_response(&response, &config));
    }
}
