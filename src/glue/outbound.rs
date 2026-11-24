//! Outbound `fetch()` shared by the page, OpenAI and Discord transports: a request with its own
//! headers, an `AbortController` for timeouts and early stops, and the raw `web_sys::Response`
//! (the `worker::Response` wrapper drops `statusText`, which the error texts need).

use futures_util::StreamExt;
use la_commu_core::io::TransportError;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{AbortController, AbortSignal, RequestInit, RequestRedirect, WorkerGlobalScope};
use worker::ByteStream;

/// The text of a JavaScript exception (`TypeError: Network connection lost.`).
pub fn js_error(value: &JsValue) -> String {
    if let Some(text) = value.as_string() {
        return text;
    }
    if let Some(error) = value.dyn_ref::<js_sys::Error>() {
        return String::from(error.to_string());
    }
    format!("{value:?}")
}

/// One request.
pub struct Outgoing<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: Option<&'a str>,
    /// `redirect: "manual"`: a 3xx is returned as is (page fetches check every hop).
    pub manual_redirect: bool,
}

/// A fresh `AbortController`.
pub fn controller() -> Result<AbortController, TransportError> {
    AbortController::new().map_err(|e| TransportError::connection(js_error(&e)))
}

/// Sends `request` with `signal`. A `fetch()` exception is a connection error; an exception
/// after the signal fired is an abort.
pub async fn send(
    request: &Outgoing<'_>,
    signal: &AbortSignal,
) -> Result<web_sys::Response, TransportError> {
    let headers = web_sys::Headers::new().map_err(|e| TransportError::connection(js_error(&e)))?;
    for (name, value) in request.headers {
        headers
            .set(name, value)
            .map_err(|e| TransportError::connection(js_error(&e)))?;
    }
    let init = RequestInit::new();
    init.set_method(request.method);
    init.set_headers(headers.as_ref());
    if let Some(body) = request.body {
        init.set_body(&JsValue::from_str(body));
    }
    if request.manual_redirect {
        init.set_redirect(RequestRedirect::Manual);
    }
    init.set_signal(Some(signal));
    let global: WorkerGlobalScope = js_sys::global().unchecked_into();
    let outcome = JsFuture::from(global.fetch_with_str_and_init(request.url, &init)).await;
    match outcome {
        Ok(value) => value
            .dyn_into::<web_sys::Response>()
            .map_err(|v| TransportError::connection(js_error(&v))),
        Err(e) if signal.aborted() => Err(TransportError::aborted(js_error(&e))),
        Err(e) => Err(TransportError::connection(js_error(&e))),
    }
}

/// A response header (`None` when absent or unreadable).
pub fn header(response: &web_sys::Response, name: &str) -> Option<String> {
    response.headers().get(name).ok().flatten()
}

/// Reads a whole body as text (Discord bodies are small JSON documents).
pub async fn read_text(response: &web_sys::Response) -> Result<String, TransportError> {
    let promise = response
        .text()
        .map_err(|e| TransportError::connection(js_error(&e)))?;
    let value = JsFuture::from(promise)
        .await
        .map_err(|e| TransportError::connection(js_error(&e)))?;
    Ok(value.as_string().unwrap_or_default())
}

/// Reads a body up to `max` bytes. Returns the bytes and whether the body was longer (the rest
/// is cancelled, which closes the connection).
pub async fn read_capped(
    response: &web_sys::Response,
    max: usize,
    signal: &AbortSignal,
) -> Result<(Vec<u8>, bool), TransportError> {
    let Some(stream) = response.body() else {
        return Ok((Vec::new(), false));
    };
    let mut stream = ByteStream::from(stream);
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| TransportError::connection(e.to_string()))?;
        if body.len() + chunk.len() > max {
            // Dropping the stream cancels the rest of the body.
            return Ok((body, true));
        }
        if body.is_empty() {
            body = chunk;
        } else {
            body.extend_from_slice(&chunk);
        }
    }
    // `ByteStream` turns an abort into the end of the stream: a short body is only trusted
    // when the signal did not fire.
    if signal.aborted() {
        return Err(TransportError::aborted("the request was aborted"));
    }
    Ok((body, false))
}
