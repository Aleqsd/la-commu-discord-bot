//! `POST /interactions` (design F1-F3). The glue's part is F1 steps 1-3: the 1 MB body cap, the
//! signature headers, and the Ed25519 check with WebCrypto, failing closed (401) on anything
//! wrong (m2). Then `core::flow::admission` parses, checks staleness, answers PING and runs
//! `status` or the admission race; its continuation (undoing an admission the user was told did
//! not start) goes to `wait_until`.

use la_commu_core::discord::{check_signature_headers, signed_message};
use la_commu_core::flow::admission;
use la_commu_core::http::{HttpReply, MAX_INTERACTION_BODY};
use la_commu_core::io::Logger;
use worker::{Context, Env, Request, Response};

use super::env;
use super::http::{read_body, respond, too_large};
use super::log::WorkerLog;

fn reject(log: &WorkerLog, reason: &str) -> worker::Result<Response> {
    log.debug(&format!("🔐 Rejected interaction: {reason}"));
    respond(HttpReply::text(
        401,
        "invalid request signature".to_string(),
    ))
}

/// Handles one interaction delivery.
pub async fn handle(
    req: Request,
    env: &Env,
    ctx: &Context,
    received_ms: u64,
) -> worker::Result<Response> {
    let isolate = env::isolate(env);
    let log = isolate.log;
    let Some(body) = read_body(&req, MAX_INTERACTION_BODY).await? else {
        return too_large();
    };
    let signature = req.headers().get("X-Signature-Ed25519").ok().flatten();
    let timestamp = req.headers().get("X-Signature-Timestamp").ok().flatten();
    let signature = match check_signature_headers(signature.as_deref(), timestamp.as_deref()) {
        Ok(signature) => signature,
        Err(reason) => return reject(&log, reason),
    };
    let Some(public_key) = isolate.public_key else {
        return reject(&log, "DISCORD_PUBLIC_KEY is missing or invalid");
    };
    let message = signed_message(timestamp.as_deref().unwrap_or_default(), &body);
    match super::crypto::verify_ed25519(&public_key, &signature, &message).await {
        Ok(true) => {}
        Ok(false) => return reject(&log, "invalid signature"),
        Err(e) => return reject(&log, &format!("signature check failed: {e}")),
    }
    let reply = match &isolate.config {
        Err(_) => admission::handle_without_config(&body, received_ms, &log),
        Ok(config) => {
            let flow_ctx = isolate.ctx(env, config);
            let answer = admission::handle_interaction(&flow_ctx, &body, received_ms).await;
            if let Some(continuation) = answer.continuation {
                ctx.wait_until(continuation);
            }
            answer.reply
        }
    };
    respond(reply)
}
