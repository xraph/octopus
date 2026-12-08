//! A body far larger than the gateway could afford to hold streams through
//! it with bounded memory.
//!
//! The gateway, the mock upstream and the client all run in this process,
//! and a counting global allocator records the peak of live heap bytes. The
//! body is generated chunk by chunk and drained by the upstream, so if any
//! hop buffered it, the peak would be at least the body's size. This file
//! holds a single test so no other test's allocations are counted.

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use support::{fingerprint, generated_body, send, spawn_upstream, Gateway, CHUNK};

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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_upload_streams_with_bounded_memory() {
    let upstream = spawn_upstream().await;
    // 5 GiB allowed, like the upload routes this exists for.
    let gw = Gateway::start(
        upstream.addr(),
        "  max_body_size: 5368709120\n  request_timeout: 300s",
        "  - {path: /upload, upstream: up, methods: [PUT]}",
    )
    .await;

    let chunks = 512 * MIB / CHUNK; // 512 MiB
    let total = (chunks * CHUNK) as u64;

    let baseline = LIVE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);

    let started = std::time::Instant::now();
    let (status, body) = send(
        http::Request::put(format!("http://{}/upload", gw.addr))
            .header(http::header::CONTENT_LENGTH, total)
            .body(generated_body(chunks))
            .unwrap(),
    )
    .await;
    let elapsed = started.elapsed();

    let peak_growth = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);
    eprintln!(
        "streamed {} MiB in {elapsed:.1?}; peak heap growth {:.1} MiB",
        total / MIB as u64,
        peak_growth as f64 / MIB as f64
    );

    assert_eq!(status, 200, "{body}");
    assert_eq!(body, format!("{total} {}", fingerprint(chunks)));
    assert_eq!(upstream.last(), Some((total, fingerprint(chunks))));
    assert_eq!(upstream.hits(), 1);

    // Buffering anywhere would cost at least the body (512 MiB). Streaming
    // costs a handful of transport buffers on three hops.
    assert!(
        peak_growth < 32 * MIB,
        "peak heap grew {:.1} MiB while streaming a {} MiB body",
        peak_growth as f64 / MIB as f64,
        total / MIB as u64
    );

    gw.stop().await;
}
