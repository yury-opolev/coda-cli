//! A long URL wrapped over hundreds of rows is stored once, not once per row.
//!
//! This binary installs a counting global allocator, so it holds exactly one
//! test: the harness runs tests of one binary on parallel threads, and any
//! other test allocating inside the measured window would be counted too.

coda_test_home::guard!();

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use coda_render::{markdown, Gutter, RenderLine};

struct Counting;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ACTIVE.load(Ordering::Relaxed) {
            BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if ACTIVE.load(Ordering::Relaxed) {
            BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if ACTIVE.load(Ordering::Relaxed) && new_size > layout.size() {
            BYTES.fetch_add(new_size - layout.size(), Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Runs `f`, returning its result and the bytes allocated while it ran.
fn measure<T>(f: impl FnOnce() -> T) -> (T, usize) {
    BYTES.store(0, Ordering::SeqCst);
    ACTIVE.store(true, Ordering::SeqCst);
    let out = f();
    ACTIVE.store(false, Ordering::SeqCst);
    (out, BYTES.load(Ordering::SeqCst))
}

fn long_url(len: usize) -> String {
    let mut url = String::from("https://example.com/");
    let mut segment = 0;
    while url.len() < len - 32 {
        url.push_str(&format!("segment{segment:05}/"));
        segment += 1;
    }
    url.push_str("?q=a%20b#frag");
    while url.len() < len {
        url.push('x');
    }
    url
}

#[test]
fn a_wrapped_url_shares_one_destination_and_allocates_far_below_one_copy_per_row() {
    let url = long_url(20_000);
    let len = url.len();
    assert_eq!(len, 20_000);
    let source = format!("see {url} end");

    let (rows, render_bytes) = measure(|| markdown::render(&source, 40));

    let links: Vec<_> = rows.iter().flat_map(|row| &row.links).collect();
    let fragments = links.len();
    assert!(fragments >= 400, "{fragments} fragments over {} rows", rows.len());
    assert_eq!(&*links[0].url, url.as_str());
    assert!(
        links.iter().all(|link| Arc::ptr_eq(&link.url, &links[0].url)),
        "every fragment shares one destination"
    );
    assert!(
        render_bytes < 40 * len,
        "render allocated {render_bytes} bytes for a {len}-byte URL over {} rows (bound {})",
        rows.len(),
        40 * len
    );

    let text_bytes: usize = rows.iter().map(|row| row.text.len()).sum();
    let row_count = rows.len();
    let first = links[0].url.clone();
    let mut gutter_bytes = 0;
    let mut guttered: Vec<RenderLine> = Vec::with_capacity(row_count);
    for row in rows {
        let (row, bytes) = measure(|| row.with_gutter(Gutter::Continuation));
        gutter_bytes += bytes;
        guttered.push(row);
    }
    let bound = text_bytes + 64 * row_count;
    assert!(
        gutter_bytes < bound,
        "with_gutter allocated {gutter_bytes} bytes over {row_count} rows of {text_bytes} text bytes (bound {bound})"
    );
    assert!(guttered
        .iter()
        .flat_map(|row| &row.links)
        .all(|link| Arc::ptr_eq(&link.url, &first)));
    eprintln!(
        "link_allocation: L={len} rows={row_count} fragments={fragments} render_bytes={render_bytes} \
         render_bound={} gutter_bytes={gutter_bytes} gutter_bound={bound}",
        40 * len
    );

    // A preformatted line with no URL costs what a plain preformatted wrap
    // does: no per-row source pieces are built just to find nothing to link.
    let line = "let value = compute(alpha, beta, gamma); // no links on this line ".repeat(300);
    let (plain, plain_bytes) = measure(|| coda_render::text::wrap_preformatted(&line, 40));
    let (linked, linked_bytes) = measure(|| coda_render::links::preformatted_rows(&line, 40));
    assert_eq!(linked.iter().map(|(t, _)| t.clone()).collect::<Vec<_>>(), plain);
    // Row strings, the wrapper's Vec<String> (at most doubled) and the result vector.
    let strings: usize = linked.iter().map(|(t, _)| t.capacity()).sum();
    let outer = linked.len() * std::mem::size_of::<(String, Vec<coda_render::LinkSpan>)>();
    let bound = strings + 2 * outer;
    eprintln!("link_allocation: plain_bytes={plain_bytes} linked_bytes={linked_bytes} bound={bound}");
    assert!(
        plain_bytes <= bound && linked_bytes <= bound,
        "URL-free preformatted line: plain {plain_bytes}, linked {linked_bytes} bytes (bound {bound})"
    );
}
