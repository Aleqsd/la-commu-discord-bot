//! `core::io::PageClient` over `fetch()` (design 5.1): `redirect: manual` so `core::fetch` checks
//! every hop, the bot's `User-Agent`, `Accept: */*`, the cookie jar's `Cookie`, and one
//! `AbortController` shared by the hops of a fetch so the total deadline can stop them all.

use std::cell::RefCell;

use futures_util::StreamExt;
use la_commu_core::io::{PageBody, PageClient, PageHead, PageRequest, TransportError};
use web_sys::{AbortController, AbortSignal};
use worker::{ByteStream, Headers};

use super::outbound::{self, Outgoing};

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

/// A page body read chunk by chunk (`ByteStream` over the response's `ReadableStream`).
pub struct WorkerPageBody {
    stream: Option<ByteStream>,
    signal: AbortSignal,
}

impl PageBody for WorkerPageBody {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        let Some(stream) = self.stream.as_mut() else {
            return Ok(None);
        };
        match stream.next().await {
            Some(Ok(chunk)) => Ok(Some(chunk)),
            Some(Err(e)) => {
                self.stream = None;
                Err(TransportError::connection(e.to_string()))
            }
            None => {
                self.stream = None;
                // An abort ends the stream silently: a short body is trusted only when the
                // signal did not fire (platform reference 2.7).
                if self.signal.aborted() {
                    Err(TransportError::aborted("the download was aborted"))
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn cancel(self) {
        // Dropping the stream cancels it (wasm-streams cancels on drop), which closes the
        // connection instead of leaving the body pending.
        drop(self.stream);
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
            stream: response.body().map(ByteStream::from),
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
