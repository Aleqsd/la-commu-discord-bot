//! The workers-rs glue (design 7.3): each module implements one port of `core::io` with `worker`
//! types, or adapts one entrypoint to a `core::flow` function. No business rule lives here.

pub mod admin;
pub mod consumer;
pub mod crypto;
pub mod discord_http;
pub mod env;
pub mod http;
pub mod interactions;
pub mod log;
pub mod openai_http;
pub mod outbound;
pub mod page_client;
pub mod queues;
pub mod store_client;
pub mod store_do;
pub mod timer;
pub mod txn;

use wasm_bindgen::JsValue;

/// Isolate start (design 1.2, 5.5): a panic hook that logs `🛑 panic: {info}` before the
/// runtime's own hook (which marks the instance for re-initialization), then the warm-up, which
/// compiles the hot paths while the isolate starts instead of during the first request.
///
/// The warm-up is steps 1-2 of design 5.5 (`warmup::run`, gate 5.7.1's 5 ms). Edge gate 5.7.4 d
/// switches this call to `warmup::run_full` (all five steps) when the first invocation is shown
/// not to pay for start-up CPU (`docs/operations.md`).
pub fn start() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        web_sys::console::error_1(&JsValue::from_str(&format!("🛑 panic: {info}")));
        previous(info);
    }));
    std::hint::black_box(la_commu_core::warmup::run());
}
