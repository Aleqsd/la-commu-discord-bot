//! Pure HTTP routing of the `fetch` entrypoint (design 1.2, F11, F12): a `match` on method and
//! path, the health body and the constant-time admin token check.

use crate::io::HttpMethod;

/// The health body (Python `json.dumps` spacing).
pub const HEALTH_OK: &str = "{\"status\": \"ok\"}";
/// The health body when the configuration or the public key does not parse.
pub const HEALTH_MISCONFIGURED: &str = "{\"status\": \"misconfigured\"}";
/// `Content-Type` of the health answers.
pub const HEALTH_CONTENT_TYPE: &str = "application/json; charset=utf-8";
/// Interaction bodies larger than this get 413 (F1 step 1).
pub const MAX_INTERACTION_BODY: usize = 1024 * 1024;

/// Admin routes (F12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminRoute {
    HistoryImport,
    HistoryExport,
    HistoryCount,
    /// `DELETE /admin/history?key=…`
    HistoryDelete,
    Requests,
    Probe,
    /// `GET /admin/probe/{id}`
    ProbeGet(String),
    ProbeCpu,
}

/// Where a request goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Interactions,
    Health,
    Admin(AdminRoute),
    NotFound,
    /// A known path with another method (aiohttp parity): the allowed methods.
    MethodNotAllowed(&'static str),
}

fn admin_route(method: HttpMethod, path: &str) -> Option<Result<AdminRoute, &'static str>> {
    use HttpMethod::*;
    let rest = path.strip_prefix("/admin/")?;
    let route = match rest {
        "history/import" => (method == Post)
            .then_some(AdminRoute::HistoryImport)
            .ok_or("POST"),
        "history/export" => (method == Get)
            .then_some(AdminRoute::HistoryExport)
            .ok_or("GET"),
        "history/count" => (method == Get)
            .then_some(AdminRoute::HistoryCount)
            .ok_or("GET"),
        "history" => (method == Delete)
            .then_some(AdminRoute::HistoryDelete)
            .ok_or("DELETE"),
        "requests" => (method == Get).then_some(AdminRoute::Requests).ok_or("GET"),
        "probe" => (method == Post).then_some(AdminRoute::Probe).ok_or("POST"),
        "probe/cpu" => (method == Post)
            .then_some(AdminRoute::ProbeCpu)
            .ok_or("POST"),
        _ => {
            let id = rest.strip_prefix("probe/")?;
            if id.is_empty() || id.contains('/') {
                return None;
            }
            (method == Get)
                .then(|| AdminRoute::ProbeGet(id.to_string()))
                .ok_or("GET")
        }
    };
    Some(route)
}

/// Routes `method path` (the path without the query string).
pub fn route(method: HttpMethod, path: &str) -> Route {
    match path {
        "/" | "/health" | "/healthz" => match method {
            HttpMethod::Get | HttpMethod::Head => Route::Health,
            _ => Route::MethodNotAllowed("GET, HEAD"),
        },
        "/interactions" => match method {
            HttpMethod::Post => Route::Interactions,
            _ => Route::MethodNotAllowed("POST"),
        },
        _ => match admin_route(method, path) {
            Some(Ok(r)) => Route::Admin(r),
            Some(Err(allowed)) => Route::MethodNotAllowed(allowed),
            None => Route::NotFound,
        },
    }
}

/// An HTTP answer built by core code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

impl HttpReply {
    pub fn json(status: u16, body: String) -> HttpReply {
        HttpReply {
            status,
            content_type: "application/json",
            body,
        }
    }

    pub fn text(status: u16, body: String) -> HttpReply {
        HttpReply {
            status,
            content_type: "text/plain; charset=utf-8",
            body,
        }
    }

    pub fn not_found() -> HttpReply {
        HttpReply::text(404, "404: Not Found".to_string())
    }

    pub fn method_not_allowed() -> HttpReply {
        HttpReply::text(405, "405: Method Not Allowed".to_string())
    }
}

/// The health answer (F11). `HEAD` gets the same status and headers without a body.
pub fn health(method: HttpMethod, healthy: bool) -> HttpReply {
    let (status, body) = if healthy {
        (200, HEALTH_OK)
    } else {
        (503, HEALTH_MISCONFIGURED)
    };
    HttpReply {
        status,
        content_type: HEALTH_CONTENT_TYPE,
        body: if method == HttpMethod::Head {
            String::new()
        } else {
            body.to_string()
        },
    }
}

/// Constant-time comparison of the `Authorization` header with `Bearer {token}` (m2). `false`
/// when the token is unset.
pub fn admin_authorized(header: Option<&str>, token: Option<&str>) -> bool {
    let (Some(header), Some(token)) = (header, token) else {
        return false;
    };
    let Some(given) = header.strip_prefix("Bearer ") else {
        return false;
    };
    let a = given.as_bytes();
    let b = token.as_bytes();
    // Compare every byte of the longer input, so the time depends only on the lengths.
    let n = a.len().max(b.len());
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
}

/// The value of `name` in a query string (`a=1&b=2`), percent-decoded.
pub fn query_param(query: &str, name: &str) -> Option<String> {
    crate::pyurl::parse_qsl(query, true)
        .into_iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v)
}

/// A calibrated busy loop for the CPU probes (design 5.7.4a); returns a value derived from the
/// work so it is not optimized away.
pub fn cpu_burn(iterations: u64) -> u64 {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    for i in 0..iterations {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x = x.wrapping_add(std::hint::black_box(i));
    }
    std::hint::black_box(x)
}

#[cfg(test)]
mod tests {
    use super::*;
    use HttpMethod::*;

    #[test]
    fn health_routes() {
        // HLT-01: GET and HEAD on /, /health and /healthz; 404 elsewhere; 405 on other methods.
        for path in ["/", "/health", "/healthz"] {
            assert_eq!(route(Get, path), Route::Health);
            assert_eq!(route(Head, path), Route::Health);
            assert_eq!(route(Post, path), Route::MethodNotAllowed("GET, HEAD"));
        }
        let r = health(Get, true);
        assert_eq!(
            (r.status, r.body.as_str(), r.content_type),
            (
                200,
                "{\"status\": \"ok\"}",
                "application/json; charset=utf-8"
            )
        );
        assert_eq!(health(Head, true).body, "");
        assert_eq!(health(Get, false).status, 503);
        assert_eq!(health(Get, false).body, "{\"status\": \"misconfigured\"}");
        assert_eq!(route(Get, "/nope"), Route::NotFound);
        assert_eq!(route(Post, "/interactions"), Route::Interactions);
        assert_eq!(route(Get, "/interactions"), Route::MethodNotAllowed("POST"));
    }

    #[test]
    fn admin_routes_and_token() {
        assert_eq!(
            route(Post, "/admin/history/import"),
            Route::Admin(AdminRoute::HistoryImport)
        );
        assert_eq!(
            route(Delete, "/admin/history"),
            Route::Admin(AdminRoute::HistoryDelete)
        );
        assert_eq!(
            route(Get, "/admin/probe/probe-1"),
            Route::Admin(AdminRoute::ProbeGet("probe-1".into()))
        );
        assert_eq!(
            route(Post, "/admin/probe/cpu"),
            Route::Admin(AdminRoute::ProbeCpu)
        );
        assert_eq!(route(Get, "/admin/probe"), Route::MethodNotAllowed("POST"));
        assert_eq!(route(Get, "/admin/other"), Route::NotFound);
        assert!(admin_authorized(Some("Bearer secret"), Some("secret")));
        assert!(!admin_authorized(Some("Bearer secreT"), Some("secret")));
        assert!(!admin_authorized(Some("Bearer secret2"), Some("secret")));
        assert!(!admin_authorized(Some("secret"), Some("secret")));
        assert!(!admin_authorized(Some("Bearer secret"), None));
        assert!(!admin_authorized(None, Some("secret")));
        assert_eq!(query_param("key=a%20b&x=1", "key").as_deref(), Some("a b"));
        assert_ne!(cpu_burn(1000), cpu_burn(1001));
    }
}
