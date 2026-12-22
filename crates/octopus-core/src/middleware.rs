//! Middleware trait and utilities

use crate::{Error, Result};
use async_trait::async_trait;
use bytes::Bytes;
use http::{Request, Response};
use http_body_util::Full;
use std::fmt;
use std::sync::Arc;

/// Body type alias
pub type Body = Full<Bytes>;

/// Request extension the gateway sets on a request it will answer by opening a
/// WebSocket to the upstream if the chain lets it through.
///
/// The gateway decides this, not the client's headers alone, so a middleware
/// can rely on it: a request without the extension is proxied as plain HTTP.
/// Such a request has no body, and the messages that follow the upgrade never
/// pass through the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebSocketRequest;

/// Response extension the gateway sets when the upstream's body is an
/// open-ended stream: Server-Sent Events, or a gRPC response.
///
/// Such a body is never read into memory, whatever
/// [`Middleware::needs_response_body`] says, because it may not end. The
/// response runs through the chain with an empty placeholder body, so a
/// middleware that would compress, store or rewrite the body must return the
/// response as it is when it finds this extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveBody;

/// Middleware trait for request/response processing
#[async_trait]
pub trait Middleware: Send + Sync + fmt::Debug {
    /// Process a request
    ///
    /// # Arguments
    ///
    /// * `req` - The incoming HTTP request
    /// * `next` - The next middleware/handler in the chain
    ///
    /// # Returns
    ///
    /// Returns the HTTP response or an error
    async fn call(&self, req: Request<Body>, next: Next) -> Result<Response<Body>>;

    /// Whether this middleware reads, replaces or replays the body of a
    /// request with these `parts` (method, URI, headers, extensions).
    ///
    /// The gateway streams large request bodies straight to the upstream
    /// rather than holding them in memory. A streamed request still runs
    /// through the middleware chain, but `req` carries an **empty**
    /// placeholder body; the real one is forwarded after the chain. If any
    /// middleware in the chain returns `true` for a request, that request's
    /// body is buffered instead (up to `max_body_size`) and every middleware
    /// sees it, as before streaming existed. Calling `next.run` more than once
    /// (to retry) also needs a buffered body.
    ///
    /// Defaults to `true`, so a middleware written without streaming in mind
    /// keeps seeing the body. Return `false` when the middleware never looks at
    /// or replaces the request body, so large uploads can stream through it.
    fn needs_request_body(&self, _parts: &http::request::Parts) -> bool {
        true
    }

    /// Whether this middleware reads, replaces or rewrites the body of the
    /// upstream response `resp` (status, headers) to the request `req`.
    ///
    /// The gateway streams upstream response bodies straight to the client
    /// rather than holding them in memory. It decides once the upstream's
    /// response head has arrived: if no middleware in the chain returns `true`,
    /// the response runs back through the chain with an **empty** placeholder
    /// body, and the upstream's body is attached after the chain. A middleware
    /// may still change the status and headers of such a response. One that
    /// returns a different response object instead (an error, a cached copy)
    /// replaces the upstream response entirely, and its body is dropped.
    ///
    /// `req` is the request as it reached the end of the chain.
    ///
    /// Defaults to `true`, so a middleware written without streaming in mind
    /// keeps seeing the body. Return `false` when, for this request and
    /// response, the middleware leaves the body alone, so large downloads can
    /// stream through it. The answer must agree with what `call` then does: a
    /// middleware that returns `false` and then compresses or caches the body
    /// would see the empty placeholder.
    ///
    /// Not asked about a response marked [`LiveBody`], which always streams.
    fn needs_response_body(
        &self,
        _req: &http::request::Parts,
        _resp: &http::response::Parts,
    ) -> bool {
        true
    }
}

/// Type alias for the final handler function
pub type HandlerFn = Box<
    dyn Fn(
            Request<Body>,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Response<Body>>> + Send>>
        + Send
        + Sync,
>;

/// Represents the next middleware/handler in the chain
pub struct Next {
    middleware_stack: Arc<[Arc<dyn Middleware>]>,
    index: usize,
    final_handler: Option<Arc<HandlerFn>>,
}

impl Next {
    /// Create a new Next from a middleware stack
    pub fn new(middleware_stack: Arc<[Arc<dyn Middleware>]>) -> Self {
        Self {
            middleware_stack,
            index: 0,
            final_handler: None,
        }
    }

    /// Create a new Next with a final handler
    pub fn with_handler(middleware_stack: Arc<[Arc<dyn Middleware>]>, handler: HandlerFn) -> Self {
        Self {
            middleware_stack,
            index: 0,
            final_handler: Some(Arc::new(handler)),
        }
    }

    /// Run the next middleware or final handler
    pub async fn run(self, req: Request<Body>) -> Result<Response<Body>> {
        if let Some(middleware) = self.middleware_stack.get(self.index) {
            let next = Self {
                middleware_stack: Arc::clone(&self.middleware_stack),
                index: self.index + 1,
                final_handler: self.final_handler.clone(),
            };
            middleware.call(req, next).await
        } else if let Some(handler) = self.final_handler {
            // Call the final handler
            handler(req).await
        } else {
            // Reached end of chain without handler
            Err(Error::Internal(
                "Middleware chain completed without handler".to_string(),
            ))
        }
    }
}

impl Clone for Next {
    fn clone(&self) -> Self {
        Self {
            middleware_stack: Arc::clone(&self.middleware_stack),
            index: self.index,
            final_handler: self.final_handler.clone(),
        }
    }
}

impl fmt::Debug for Next {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Next")
            .field("index", &self.index)
            .field("remaining", &(self.middleware_stack.len() - self.index))
            .finish()
    }
}

/// Helper macro for creating simple middleware
#[macro_export]
macro_rules! middleware_fn {
    ($name:ident, $func:expr) => {
        #[derive(Debug)]
        struct $name;

        #[async_trait]
        impl Middleware for $name {
            async fn call(&self, req: Request<Body>, next: Next) -> Result<Response<Body>> {
                $func(req, next).await
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct TestMiddleware {
        name: String,
    }

    #[async_trait]
    impl Middleware for TestMiddleware {
        async fn call(&self, req: Request<Body>, next: Next) -> Result<Response<Body>> {
            println!("Middleware: {}", self.name);
            next.run(req).await
        }
    }

    #[tokio::test]
    async fn test_middleware_chain() {
        let middleware1 = Arc::new(TestMiddleware {
            name: "first".to_string(),
        }) as Arc<dyn Middleware>;

        let middleware2 = Arc::new(TestMiddleware {
            name: "second".to_string(),
        }) as Arc<dyn Middleware>;

        let stack: Arc<[Arc<dyn Middleware>]> = Arc::new([middleware1, middleware2]);
        let next = Next::new(stack);

        let req = Request::builder()
            .uri("/test")
            .body(Body::from("test"))
            .unwrap();

        let result = next.run(req).await;
        assert!(result.is_err()); // Should error at end of chain
    }
}
