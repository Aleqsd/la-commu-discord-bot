//! Raw wasm exports over `la_commu_core::extract`, with no wasm-bindgen, so `bench/*.mjs` can
//! time the extractor in V8 (the engine of workerd) with plain `WebAssembly.Instance` calls.
//!
//! Memory protocol: the caller allocates input buffers with `wb_alloc`, copies the bytes in,
//! and passes pointers and lengths. Synthetic pages are written by `wb_synthetic`, whose length
//! is then read with `wb_last_len`.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::todo,
    clippy::unimplemented
)]

use std::sync::atomic::{AtomicUsize, Ordering};

use la_commu_core::extract::{self, synthetic, Limits, PageInput};

static LAST_LEN: AtomicUsize = AtomicUsize::new(0);

/// Allocates `len` bytes and leaks them to the caller.
#[no_mangle]
pub extern "C" fn wb_alloc(len: usize) -> *mut u8 {
    let mut v = Vec::<u8>::with_capacity(len);
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

/// Frees a buffer from `wb_alloc`.
///
/// # Safety
/// `p` must come from `wb_alloc(cap)` and must not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn wb_free(p: *mut u8, cap: usize) {
    if !p.is_null() {
        // SAFETY: per the contract above, `p` owns a `Vec<u8>` allocation of capacity `cap`.
        drop(unsafe { Vec::from_raw_parts(p, 0, cap) });
    }
}

/// # Safety
/// `p` must point to `len` readable bytes (or be dangling with `len == 0`).
unsafe fn bytes<'a>(p: *const u8, len: usize) -> &'a [u8] {
    if p.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: guaranteed by the caller.
    unsafe { std::slice::from_raw_parts(p, len) }
}

fn checksum(out: &extract::Extracted) -> u32 {
    let n = out.text.len() + out.links.len() * 31 + out.kept_tags + usize::from(out.stop.is_some());
    u32::try_from(n & 0xFFFF_FFFF).unwrap_or(u32::MAX)
}

/// Extracts a page with the production caps (UTF-8, `text/html`) and, with `section`, also
/// builds its links section from the result.
fn run_extract(body: &[u8], base: &[u8], source: &[u8], section: bool) -> u32 {
    let (Ok(base), Ok(source)) = (std::str::from_utf8(base), std::str::from_utf8(source)) else {
        return 0;
    };
    let input = PageInput {
        body,
        media_type: "text/html",
        charset: Some("utf-8"),
        final_url: base,
        source_url: source,
    };
    let out = extract::extract(&input, &Limits::DEFAULT);
    let extra = if section {
        out.links_section(source).len()
    } else {
        0
    };
    checksum(&out).wrapping_add(u32::try_from(extra & 0xFFFF).unwrap_or(0))
}

/// Extracts a page with the production caps (UTF-8, `text/html`): the extraction of phase 1
/// (design F4), the work gate 5.7.1 times.
///
/// # Safety
/// Each pointer must point to the given number of readable bytes; `base` and `source` must be UTF-8.
#[no_mangle]
pub unsafe extern "C" fn wb_extract(
    body: *const u8,
    body_len: usize,
    base: *const u8,
    base_len: usize,
    source: *const u8,
    source_len: usize,
) -> u32 {
    // SAFETY: forwarded from this function's contract.
    let (body, base, source) = unsafe {
        (
            bytes(body, body_len),
            bytes(base, base_len),
            bytes(source, source_len),
        )
    };
    run_extract(body, base, source, false)
}

/// [`wb_extract`] followed by the page's links section, which phase 2 builds (design F5): reported
/// beside the gated numbers.
///
/// # Safety
/// Each pointer must point to the given number of readable bytes; `base` and `source` must be UTF-8.
#[no_mangle]
pub unsafe extern "C" fn wb_extract_section(
    body: *const u8,
    body_len: usize,
    base: *const u8,
    base_len: usize,
    source: *const u8,
    source_len: usize,
) -> u32 {
    // SAFETY: forwarded from this function's contract.
    let (body, base, source) = unsafe {
        (
            bytes(body, body_len),
            bytes(base, base_len),
            bytes(source, source_len),
        )
    };
    run_extract(body, base, source, true)
}

/// The isolate warm-up that `#[event(start)]` runs (design 5.5, `core::warmup::run`): the 64 KB
/// synthetic extraction and its links section, then the text prompt and the request bodies.
#[no_mangle]
pub extern "C" fn wb_warmup() -> u32 {
    u32::try_from(la_commu_core::warmup::run() & 0xFFFF_FFFF).unwrap_or(u32::MAX)
}

/// The five steps of design 5.5 (`core::warmup::run_full`): [`wb_warmup`], then the response
/// parsing, post-processing, keys and embeds. Reported for edge gate 5.7.4 d, not gated.
#[no_mangle]
pub extern "C" fn wb_warmup_full() -> u32 {
    u32::try_from(la_commu_core::warmup::run_full() & 0xFFFF_FFFF).unwrap_or(u32::MAX)
}

/// The extractor part of the warm-up alone (step 1 of design 5.5), for comparison.
#[no_mangle]
pub extern "C" fn wb_warmup_extractor() -> u32 {
    u32::try_from(synthetic::warm_up_extractor() & 0xFFFF_FFFF).unwrap_or(u32::MAX)
}

/// Writes a synthetic page (0 adversarial, 1 dense, 2 spa, 3 warm-up) of about `len` bytes and
/// returns its address; its length is `wb_last_len()`. The page is never freed (the benchmark
/// builds a handful).
#[no_mangle]
pub extern "C" fn wb_synthetic(kind: u32, len: usize) -> *mut u8 {
    let name = match kind {
        0 => "adversarial",
        1 => "dense",
        2 => "spa",
        _ => "warmup",
    };
    let page = synthetic::page(name, len).unwrap_or_default().into_bytes();
    let mut page = std::mem::ManuallyDrop::new(page);
    LAST_LEN.store(page.len(), Ordering::Relaxed);
    page.as_mut_ptr()
}

/// Length of the last `wb_synthetic` page.
#[no_mangle]
pub extern "C" fn wb_last_len() -> usize {
    LAST_LEN.load(Ordering::Relaxed)
}
