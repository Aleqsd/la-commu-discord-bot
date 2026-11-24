//! `core::io::StoreApi` over the stub of the single Store instance (`STORE.get_by_name("main")`,
//! design 2.1): `{method} https://store/v1/{route}?{query}` with the raw body. The host is
//! ignored by the runtime; the DO routes on the path.

use std::rc::Rc;

use js_sys::Uint8Array;
use la_commu_core::io::{HttpMethod, StoreApi, StoreError, StoreHttpRequest, StoreHttpResponse};
use worker::{Env, Method, Request, RequestInit, Stub};

/// The DO binding (`wrangler.jsonc`).
pub const BINDING: &str = "STORE";
/// The single instance (history is global, design 2.1).
pub const INSTANCE: &str = "main";

/// The stub of one invocation (an error when the binding is missing, reported on each call).
#[derive(Clone)]
pub struct StoreStub {
    stub: Rc<Result<Stub, String>>,
}

impl StoreStub {
    pub fn new(env: &Env) -> Self {
        let stub = env
            .durable_object(BINDING)
            .and_then(|ns| ns.get_by_name(INSTANCE))
            .map_err(|e| format!("no Store stub: {e}"));
        StoreStub {
            stub: Rc::new(stub),
        }
    }
}

fn method(m: HttpMethod) -> Method {
    match m {
        HttpMethod::Get => Method::Get,
        HttpMethod::Head => Method::Head,
        HttpMethod::Post => Method::Post,
        HttpMethod::Put => Method::Put,
        HttpMethod::Patch => Method::Patch,
        HttpMethod::Delete => Method::Delete,
    }
}

fn hex_digit(nibble: u8) -> char {
    char::from_digit(u32::from(nibble), 16)
        .unwrap_or('0')
        .to_ascii_uppercase()
}

/// `application/x-www-form-urlencoded` without `+` (unreserved bytes kept, the rest `%XX`).
fn encode_component(out: &mut String, value: &str) {
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(hex_digit(b >> 4));
            out.push(hex_digit(b & 0x0f));
        }
    }
}

/// The DO URL of a request.
pub fn url(request: &StoreHttpRequest) -> String {
    let mut url = String::with_capacity(24 + request.route.len());
    url.push_str("https://store/v1/");
    url.push_str(&request.route);
    for (i, (key, value)) in request.query.iter().enumerate() {
        url.push(if i == 0 { '?' } else { '&' });
        encode_component(&mut url, key);
        url.push('=');
        encode_component(&mut url, value);
    }
    url
}

impl StoreApi for StoreStub {
    async fn call(&self, request: StoreHttpRequest) -> Result<StoreHttpResponse, StoreError> {
        let stub = match self.stub.as_ref() {
            Ok(stub) => stub,
            Err(e) => return Err(StoreError(e.clone())),
        };
        let mut init = RequestInit::new();
        init.with_method(method(request.method));
        if !matches!(request.method, HttpMethod::Get | HttpMethod::Head) {
            init.with_body(Some(Uint8Array::from(request.body.as_slice()).into()));
        }
        let call = Request::new_with_init(&url(&request), &init)
            .map_err(|e| StoreError(format!("store {}: {e}", request.route)))?;
        let mut response = stub
            .fetch_with_request(call)
            .await
            .map_err(|e| StoreError(format!("store {}: {e}", request.route)))?;
        let status = response.status_code();
        let body = response
            .bytes()
            .await
            .map_err(|e| StoreError(format!("store {}: {e}", request.route)))?;
        Ok(StoreHttpResponse { status, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_carry_the_route_and_an_encoded_query() {
        let mut request = StoreHttpRequest {
            method: HttpMethod::Get,
            route: "page".to_string(),
            query: vec![
                ("rid".to_string(), "1574869350148516532".to_string()),
                ("idx".to_string(), "0".to_string()),
            ],
            body: Vec::new(),
        };
        assert_eq!(
            url(&request),
            "https://store/v1/page?rid=1574869350148516532&idx=0"
        );
        request.route = "history_delete".to_string();
        request.query = vec![(
            "key".to_string(),
            "https://a.com/x?y=1&z|stub studio|lévy~".to_string(),
        )];
        assert_eq!(
            url(&request),
            "https://store/v1/history_delete?key=https%3A%2F%2Fa.com%2Fx%3Fy%3D1%26z%7Cstub%20studio%7Cl%C3%A9vy~"
        );
        request.query.clear();
        assert_eq!(url(&request), "https://store/v1/history_delete");
    }
}
