//! A download far larger than the gateway could afford to hold streams
//! through it with bounded memory.
//!
//! The gateway, the mock upstream and the client all run in this process,
//! and a counting global allocator records the peak of live heap bytes. The
//! upstream generates the body chunk by chunk and the client drains it, so if
//! any hop buffered it, the peak would be at least the body's size. This file
//! holds a single test so no other test's allocations are counted.

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use support::{download, fingerprint, spawn_upstream, Gateway, CHUNK};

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
async fn large_download_streams_with_bounded_memory() {
    let upstream = spawn_upstream().await;
    // The default chain (compression on) and a client that accepts gzip: a
    // binary download is not compressed, so nothing needs its body.
    let gw = Gateway::start(
        upstream.addr(),
        "  request_timeout: 300s",
        "  - {path: /download, upstream: up, methods: [GET]}",
    )
    .await;

    let chunks = 512 * MIB / CHUNK; // 512 MiB
    let total = (chunks * CHUNK) as u64;

    let baseline = LIVE.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);

    let started = std::time::Instant::now();
    let got = download(
        http::Request::get(format!("http://{}/download", gw.addr))
            .header("x-upstream-respond-chunks", chunks.to_string())
            .header("x-upstream-respond-sized", "1")
            .header(http::header::ACCEPT_ENCODING, "gzip, br")
            .body(http_body_util::Full::new(bytes::Bytes::new()))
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

    assert_eq!(got.status, 200);
    assert!(!got.truncated);
    assert_eq!(got.bytes, total);
    assert_eq!(got.fingerprint, fingerprint(chunks));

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
