//! la-commu-discord-bot on Cloudflare Workers.
//!
//! This crate is the workers-rs glue: the `fetch`, `queue` and `start` entrypoints and the
//! `Store` Durable Object class. All behaviour lives in the `la-commu-core` crate, which has no
//! `worker` dependency and is re-exported here as `core_logic`.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::todo,
        clippy::unimplemented
    )
)]

mod glue;

pub use glue::store_do::Store;
pub use la_commu_core as core_logic;

use worker::{event, Context, Env, MessageBatch, Request, Response};

/// HTTP: `/interactions`, `/health` and `/admin/*` (design 1.2).
#[event(fetch)]
async fn fetch(req: Request, env: Env, ctx: Context) -> worker::Result<Response> {
    glue::http::handle(req, env, ctx).await
}

/// Queues: `lacommu-sources`, `lacommu-dispatch`, `lacommu-timers` and `lacommu-dlq`.
#[event(queue)]
async fn queue(batch: MessageBatch<()>, env: Env, _ctx: Context) -> worker::Result<()> {
    glue::consumer::handle(batch, env).await;
    Ok(())
}

/// Isolate start: panic hook and warm-up (design 5.5).
#[event(start)]
fn start() {
    glue::start();
}
