//! `core::io::PageClient` over `fetch()` (design 5.1): `redirect: manual` so `core::fetch` checks
//! every hop, the bot's `User-Agent`, `Accept: */*`, the cookie jar's `Cookie`, and one
//! `AbortController` shared by the hops of a fetch so the total deadline can stop them all.
//!
//! A body is read by `page_body.js` on the runtime's side, up to the limit `core::fetch` asks
//! for, and crosses into wasm in one copy (design 5.1, M1). Streamed through `ByteStream`, every
//! network chunk cost a JavaScript read, a future wake-up and a copy into wasm: about 40 µs per
//! chunk at the edge gate.

use std::cell::RefCell;

use js_sys::{Promise, Uint8Array};
use la_commu_core::io::{BodyBytes, PageBody, PageClient, PageHead, PageRequest, TransportError};
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{AbortController, AbortSignal, ReadableStream};
use worker::Headers;

use super::outbound::{self, js_error, Outgoing};

#[wasm_bindgen(module = "/src/glue/page_body.js")]
extern "C" {
    /// Reads `stream` to its end or to `limit` bytes into one `Uint8Array`, cancelling the rest;
    /// resolves to a [`BodyRead`].
    #[wasm_bindgen(js_name = readBody, catch)]
    fn read_body(stream: &ReadableStream, limit: u32, size_hint: u32) -> Result<Promise, JsValue>;

    /// Cancels an unread body.
    #[wasm_bindgen(js_name = cancelBody)]
    fn cancel_body(stream: &ReadableStream);
}

#[wasm_bindgen]
extern "C" {
    /// What `readBody` resolves to: `{bytes, reads}`.
    type BodyRead;

    #[wasm_bindgen(method, getter)]
    fn bytes(this: &BodyRead) -> Uint8Array;

    #[wasm_bindgen(method, getter)]
    fn reads(this: &BodyRead) -> u32;
}

/// `ByteStream` (workers-rs 0.9.0) ended a stream on this error instead of failing; an abort
/// then made the body short.
const BYTESTREAM_END_OF_STREAM: &str = "Error: aborted";

/// The error of a body cut short by an abort.
fn aborted_body() -> TransportError {
    TransportError::aborted("the download was aborted")
}

/// Page fetches of one invocation.
#[derive(Default)]
pub struct WorkerPages {
    /// The controller of the fetch in progress; `abort()` takes and fires it.
    controller: RefCell<Option<AbortController>>,
}

impl WorkerPages {
    pub fn new() -> Self {
        WorkerPages::default()
    }

    fn signal(&self) -> Result<AbortSignal, TransportError> {
        let mut slot = self.controller.borrow_mut();
        if let Some(controller) = slot.as_ref() {
            return Ok(controller.signal());
        }
        let controller = outbound::controller()?;
        let signal = controller.signal();
        *slot = Some(controller);
        Ok(signal)
    }
}

/// A page body, read in one piece by `page_body.js`.
pub struct WorkerPageBody {
    /// The response's stream, until it is read or cancelled.
    stream: Option<ReadableStream>,
    signal: AbortSignal,
}

impl Drop for WorkerPageBody {
    /// A body neither read nor cancelled (an error between the head and the read) is cancelled
    /// too, which closes the connection instead of leaving the body pending.
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            cancel_body(&stream);
        }
    }
}

impl PageBody for WorkerPageBody {
    async fn read(mut self, limit: usize, size_hint: usize) -> Result<BodyBytes, TransportError> {
        let Some(stream) = self.stream.take() else {
            return Ok(BodyBytes::default());
        };
        let promise = read_body(
            &stream,
            u32::try_from(limit).unwrap_or(u32::MAX),
            u32::try_from(size_hint).unwrap_or(u32::MAX),
        )
        .map_err(|e| TransportError::connection(js_error(&e)))?;
        match JsFuture::from(promise).await {
            Ok(value) => {
                let read: BodyRead = value.unchecked_into();
                // The one copy of the body into wasm.
                let bytes = read.bytes().to_vec();
                // A short body is trusted only when the signal did not fire (platform reference
                // 2.7): an abort may end the stream early.
                if bytes.len() < limit && self.signal.aborted() {
                    return Err(aborted_body());
                }
                Ok(BodyBytes {
                    bytes,
                    reads: read.reads() as usize,
                })
            }
            Err(error) => {
                // The text `ByteStream` gave, through the same `worker::Error`: workerd rejects
                // with `Error: Network connection lost.` when the connection drops mid-body, and
                // with `AbortError: The operation was aborted` after an abort.
                let text = worker::Error::from(error).to_string();
                if text == BYTESTREAM_END_OF_STREAM && self.signal.aborted() {
                    Err(aborted_body())
                } else {
                    Err(TransportError::connection(text))
                }
            }
        }
    }

    fn cancel(mut self) {
        if let Some(stream) = self.stream.take() {
            cancel_body(&stream);
        }
    }
}

impl PageClient for WorkerPages {
    type Body = WorkerPageBody;

    async fn get(
        &self,
        request: &PageRequest,
    ) -> Result<(PageHead, WorkerPageBody), TransportError> {
        let signal = self.signal()?;
        let mut headers: Vec<(&str, &str)> =
            vec![("User-Agent", request.user_agent), ("Accept", "*/*")];
        if let Some(cookie) = request.cookie.as_deref() {
            headers.push(("Cookie", cookie));
        }
        if request.identity_encoding {
            headers.push(("Accept-Encoding", "identity"));
        }
        let response = outbound::send(
            &Outgoing {
                method: "GET",
                url: &request.url,
                headers: &headers,
                body: None,
                manual_redirect: true,
            },
            &signal,
        )
        .await?;
        // `getAll` is only meant for `Set-Cookie` in workerd, and its binding does not catch:
        // never call it with another name (platform review, Appendix A).
        let set_cookie = Headers(response.headers())
            .get_all("set-cookie")
            .unwrap_or_default();
        let head = PageHead {
            status: response.status(),
            status_text: response.status_text(),
            content_type: outbound::header(&response, "content-type"),
            content_length: outbound::header(&response, "content-length"),
            location: outbound::header(&response, "location"),
            set_cookie,
        };
        let body = WorkerPageBody {
            stream: response.body(),
            signal,
        };
        Ok((head, body))
    }

    fn abort(&self) {
        if let Some(controller) = self.controller.borrow_mut().take() {
            controller.abort();
        }
    }
}
