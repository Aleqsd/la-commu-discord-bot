//! The `fetch` entrypoint (design 1.2): routing is the pure `core::http::route`; this module turns
//! its answers into `Response`s, serves `/health` (F11), reads bodies with a cap, and hands
//! `/interactions` (F1-F3) and `/admin/*` (F12) to their modules.

use futures_util::StreamExt;
use la_commu_core::http::{self, HttpReply, Route};
use la_commu_core::io::HttpMethod;
use worker::{ByteStream, Context, Date, Env, Request, Response, ResponseBuilder};

use super::{admin, env, interactions};

/// Admin bodies (history chunks of ≤ 200 lines, probe specs) are capped like interactions.
pub const MAX_ADMIN_BODY: usize = 1024 * 1024;

/// A `Response` from a core answer, with extra headers.
pub fn respond_with(reply: HttpReply, extra: &[(&str, &str)]) -> worker::Result<Response> {
    let mut builder = ResponseBuilder::new()
        .with_status(reply.status)
        .with_header("Content-Type", reply.content_type)?;
    for (name, value) in extra {
        builder = builder.with_header(name, value)?;
    }
    Ok(builder.fixed(reply.body.into_bytes()))
}

/// A `Response` from a core answer.
pub fn respond(reply: HttpReply) -> worker::Result<Response> {
    respond_with(reply, &[])
}

/// The 413 answer of an oversized body.
pub fn too_large() -> worker::Result<Response> {
    respond(HttpReply::text(
        413,
        "413: Request Entity Too Large".to_string(),
    ))
}

/// Reads the request body, or `None` when it is larger than `max` (checked on `Content-Length`
/// first, then while streaming, so an oversized body is never buffered whole).
pub async fn read_body(req: &Request, max: usize) -> worker::Result<Option<Vec<u8>>> {
    let declared = req
        .headers()
        .get("Content-Length")?
        .and_then(|v| v.trim().parse::<u64>().ok());
    if declared.is_some_and(|n| n > max as u64) {
        return Ok(None);
    }
    let Some(stream) = req.inner().body() else {
        return Ok(Some(Vec::new()));
    };
    let mut stream = ByteStream::from(stream);
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if body.len() + chunk.len() > max {
            return Ok(None);
        }
        if body.is_empty() {
            body = chunk;
        } else {
            body.extend_from_slice(&chunk);
        }
    }
    Ok(Some(body))
}

/// Routes a request whose method may be outside `HttpMethod` (`OPTIONS`, `TRACE`, …): no route
/// accepts `PUT`, so routing it gives 405 with the path's `Allow` list, or 404.
fn route_of(method: Option<HttpMethod>, path: &str) -> Route {
    match method {
        Some(m) => http::route(m, path),
        None => match http::route(HttpMethod::Put, path) {
            Route::MethodNotAllowed(allow) => Route::MethodNotAllowed(allow),
            _ => Route::NotFound,
        },
    }
}

/// Handles one HTTP request.
pub async fn handle(req: Request, env: Env, ctx: Context) -> worker::Result<Response> {
    let received_ms = Date::now().as_millis();
    let path = req.path();
    let method = HttpMethod::parse(req.method().as_ref());
    let route = route_of(method, &path);
    // Every `/admin/*` answer, including 404 and 405, is decided after the bearer check (m2).
    if path.starts_with("/admin/") {
        return admin::handle(req, &env, route).await;
    }
    match route {
        Route::Health => {
            let isolate = env::isolate(&env);
            respond(http::health(
                method.unwrap_or(HttpMethod::Get),
                isolate.healthy(),
            ))
        }
        Route::Interactions => interactions::handle(req, &env, &ctx, received_ms).await,
        Route::MethodNotAllowed(allow) => {
            respond_with(HttpReply::method_not_allowed(), &[("Allow", allow)])
        }
        Route::NotFound | Route::Admin(_) => respond(HttpReply::not_found()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_verbs_get_405_on_known_paths_and_404_elsewhere() {
        assert_eq!(
            route_of(None, "/health"),
            Route::MethodNotAllowed("GET, HEAD")
        );
        assert_eq!(
            route_of(None, "/interactions"),
            Route::MethodNotAllowed("POST")
        );
        assert_eq!(
            route_of(None, "/admin/history/count"),
            Route::MethodNotAllowed("GET")
        );
        assert_eq!(route_of(None, "/nope"), Route::NotFound);
        assert_eq!(route_of(Some(HttpMethod::Head), "/healthz"), Route::Health);
        assert_eq!(
            route_of(Some(HttpMethod::Post), "/interactions"),
            Route::Interactions
        );
    }
}
