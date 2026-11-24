//! `/admin/*` (design F12): `Authorization: Bearer ADMIN_TOKEN` compared in constant time by
//! `core::http::admin_authorized`. Every answer is a 404 until the bearer matches, also for an
//! unknown admin path or a wrong method (m2), and when the configuration or `ADMIN_TOKEN` is
//! missing. The routes themselves are `core::flow::admin`.

use la_commu_core::flow::admin as admin_flow;
use la_commu_core::http::{admin_authorized, AdminRoute, HttpReply, Route};
use la_commu_core::io::Logger;
use worker::{Env, Request, Response};

use super::env;
use super::http::{read_body, respond, respond_with, too_large, MAX_ADMIN_BODY};

/// Handles a request on an `/admin/` path.
pub async fn handle(req: Request, env: &Env, route: Route) -> worker::Result<Response> {
    let isolate = env::isolate(env);
    let Ok(config) = &isolate.config else {
        return respond(HttpReply::not_found());
    };
    let header = req.headers().get("Authorization").ok().flatten();
    if !admin_authorized(header.as_deref(), config.admin_token.as_deref()) {
        return respond(HttpReply::not_found());
    }
    let route = match route {
        Route::Admin(route) => route,
        Route::MethodNotAllowed(allow) => {
            return respond_with(HttpReply::method_not_allowed(), &[("Allow", allow)])
        }
        _ => return respond(HttpReply::not_found()),
    };
    let Some(body) = read_body(&req, MAX_ADMIN_BODY).await? else {
        return too_large();
    };
    let query = req.url()?.query().unwrap_or_default().to_string();
    let random = if route == AdminRoute::Probe {
        match super::crypto::random_hex(8) {
            Ok(hex) => hex,
            Err(e) => {
                isolate
                    .log
                    .error(&format!("🛑 No random source for the probe id: {e}"));
                return respond(HttpReply::text(500, "no random source".to_string()));
            }
        }
    } else {
        String::new()
    };
    let ctx = isolate.ctx(env, config);
    respond(admin_flow::handle(&ctx, route, &query, &body, &random).await)
}
