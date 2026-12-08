//! Request bodies sent to upstreams.
//!
//! A request body reaches an upstream in one of two shapes:
//!
//! - **Buffered**: held in memory as `Full<Bytes>`. It can be cloned cheaply
//!   (`Bytes` is reference-counted), so a failed attempt can be replayed.
//! - **Streamed**: a [`StreamingBody`] that forwards the client's body frame by
//!   frame as the upstream connection asks for it. Memory stays bounded by
//!   the transport buffers whatever the body size, but the body can be sent
//!   only once.
//!
//! Both are carried on the upstream connection as [`UpstreamBody`].

use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

/// Boxed error carried by request bodies.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Body type of every request sent on an upstream HTTP/1.1 connection.
pub type UpstreamBody = UnsyncBoxBody<Bytes, BoxError>;

/// Wrap a buffered body for an upstream connection.
pub fn full_body(body: Full<Bytes>) -> UpstreamBody {
    body.map_err(|never| match never {}).boxed_unsync()
}

/// Box any body whose error displays, for use as the source of a
/// [`StreamingBody`]. The error is kept as text.
pub fn box_body<B>(body: B) -> UpstreamBody
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: std::fmt::Display,
{
    body.map_err(|e| -> BoxError { e.to_string().into() })
        .boxed_unsync()
}

/// The body grew past the configured maximum while it was being streamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("request body exceeds the maximum of {limit} bytes")]
pub struct BodyLimitExceeded {
    /// The maximum body size, in bytes.
    pub limit: u64,
    /// Bytes seen when the limit was crossed (including the frame that crossed it).
    pub seen: u64,
}

/// What happened to a streamed body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamOutcome {
    /// Not finished: the upstream has not read it to the end (yet).
    Pending,
    /// The client's body was forwarded to its end.
    Complete,
    /// The body passed the size limit and the stream was aborted.
    LimitExceeded,
    /// Reading the client's body failed (client disconnect, protocol error).
    ClientError,
}

impl StreamOutcome {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Complete,
            2 => Self::LimitExceeded,
            3 => Self::ClientError,
            _ => Self::Pending,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            Self::Pending => 0,
            Self::Complete => 1,
            Self::LimitExceeded => 2,
            Self::ClientError => 3,
        }
    }

    /// Whether the stream failed on the client's side (as opposed to the
    /// upstream's). Such failures must not count against the upstream.
    pub fn is_client_side_failure(self) -> bool {
        matches!(self, Self::LimitExceeded | Self::ClientError)
    }
}

#[derive(Debug, Default)]
struct ProgressInner {
    bytes: AtomicU64,
    outcome: AtomicU8,
}

/// Shared view of a [`StreamingBody`]'s progress, readable after the body has
/// been handed to the upstream connection.
#[derive(Debug, Clone, Default)]
pub struct StreamProgress {
    inner: Arc<ProgressInner>,
}

impl StreamProgress {
    /// Data bytes read from the client so far (for an aborted stream,
    /// including the frame that crossed the limit).
    pub fn bytes(&self) -> u64 {
        self.inner.bytes.load(Ordering::Acquire)
    }

    /// How the stream ended, or [`StreamOutcome::Pending`].
    pub fn outcome(&self) -> StreamOutcome {
        StreamOutcome::from_u8(self.inner.outcome.load(Ordering::Acquire))
    }

    fn set(&self, outcome: StreamOutcome) {
        self.inner.outcome.store(outcome.as_u8(), Ordering::Release);
    }
}

/// A request body forwarded to the upstream as it arrives, with
/// `max_body_size` enforced on the bytes that pass through.
///
/// The body is polled by the upstream connection, so backpressure flows from
/// the upstream socket back to the client socket and nothing is accumulated
/// here. When the running total passes the limit the stream ends with a
/// [`BodyLimitExceeded`] error, which aborts the upstream request; the
/// [`StreamProgress`] handle records that so the caller can answer `413`.
pub struct StreamingBody {
    inner: UpstreamBody,
    limit: Option<u64>,
    seen: u64,
    finished: bool,
    progress: StreamProgress,
}

impl std::fmt::Debug for StreamingBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamingBody")
            .field("limit", &self.limit)
            .field("seen", &self.seen)
            .field("finished", &self.finished)
            .finish()
    }
}

impl StreamingBody {
    /// Stream `inner`, failing once more than `limit` data bytes have passed
    /// (`None` = no limit).
    pub fn new(inner: UpstreamBody, limit: Option<u64>) -> Self {
        Self {
            inner,
            limit,
            seen: 0,
            finished: false,
            progress: StreamProgress::default(),
        }
    }

    /// Handle for reading this body's progress after it has been sent.
    pub fn progress(&self) -> StreamProgress {
        self.progress.clone()
    }

    /// Box this body for an upstream connection.
    pub fn into_upstream_body(self) -> UpstreamBody {
        UnsyncBoxBody::new(self)
    }
}

impl Body for StreamingBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if self.finished {
            return Poll::Ready(None);
        }
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => {
                this.finished = true;
                this.progress.set(StreamOutcome::Complete);
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(e))) => {
                this.finished = true;
                this.progress.set(StreamOutcome::ClientError);
                Poll::Ready(Some(Err(e)))
            }
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.seen = this.seen.saturating_add(data.len() as u64);
                    this.progress
                        .inner
                        .bytes
                        .store(this.seen, Ordering::Release);
                    if let Some(limit) = this.limit {
                        if this.seen > limit {
                            this.finished = true;
                            this.progress.set(StreamOutcome::LimitExceeded);
                            return Poll::Ready(Some(Err(Box::new(BodyLimitExceeded {
                                limit,
                                seen: this.seen,
                            }))));
                        }
                    }
                }
                Poll::Ready(Some(Ok(frame)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.finished || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        if self.finished {
            return SizeHint::with_exact(0);
        }
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use http_body_util::StreamBody;

    fn chunks(n: usize, size: usize) -> UpstreamBody {
        let frames =
            (0..n).map(move |_| Ok::<_, BoxError>(Frame::data(Bytes::from(vec![7u8; size]))));
        StreamBody::new(stream::iter(frames)).boxed_unsync()
    }

    #[tokio::test]
    async fn forwards_every_byte_under_the_limit() {
        let body = StreamingBody::new(chunks(10, 1000), Some(10_000));
        let progress = body.progress();
        let collected = body.collect().await.unwrap().to_bytes();
        assert_eq!(collected.len(), 10_000);
        assert_eq!(progress.bytes(), 10_000);
        assert_eq!(progress.outcome(), StreamOutcome::Complete);
    }

    #[tokio::test]
    async fn aborts_once_the_limit_is_passed() {
        let body = StreamingBody::new(chunks(10, 1000), Some(2_500));
        let progress = body.progress();
        let err = body.collect().await.unwrap_err();
        let exceeded = err
            .downcast_ref::<BodyLimitExceeded>()
            .expect("limit error");
        assert_eq!(exceeded.limit, 2_500);
        assert_eq!(exceeded.seen, 3_000);
        assert_eq!(progress.outcome(), StreamOutcome::LimitExceeded);
        assert!(progress.outcome().is_client_side_failure());
    }

    #[tokio::test]
    async fn no_limit_streams_everything() {
        let body = StreamingBody::new(chunks(4, 4096), None);
        let progress = body.progress();
        assert_eq!(body.collect().await.unwrap().to_bytes().len(), 4 * 4096);
        assert_eq!(progress.outcome(), StreamOutcome::Complete);
    }

    #[tokio::test]
    async fn client_errors_are_recorded() {
        let frames = vec![
            Ok::<_, BoxError>(Frame::data(Bytes::from_static(b"abc"))),
            Err::<Frame<Bytes>, BoxError>("client went away".into()),
        ];
        let body = StreamingBody::new(StreamBody::new(stream::iter(frames)).boxed_unsync(), None);
        let progress = body.progress();
        assert!(body.collect().await.is_err());
        assert_eq!(progress.outcome(), StreamOutcome::ClientError);
        assert_eq!(progress.bytes(), 3);
    }

    #[test]
    fn size_hint_passes_through() {
        let body = StreamingBody::new(full_body(Full::new(Bytes::from_static(b"hello"))), None);
        assert_eq!(body.size_hint().exact(), Some(5));
    }
}
