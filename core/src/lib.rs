//! Pure logic of la-commu-discord-bot: no `worker` dependency, so everything here builds and is
//! tested natively (`cargo test --workspace`) and compiles to `wasm32-unknown-unknown`.
//!
//! Python semantics are reproduced wherever the bot's behaviour depends on them (strings, URLs,
//! HTML parsing, charsets); see the module docs for the reference versions. The flows
//! (`flow::*`) and the Store logic (`store`) are generic over the ports in `io`, which the
//! Worker glue implements with `worker` types and the tests implement with fakes.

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

pub mod budget;
mod bytesearch;
pub mod config;
pub mod discord;
pub mod discord_http;
pub mod embeds;
pub mod extract;
pub mod fetch;
pub mod flow;
pub mod history;
pub mod http;
pub mod httpdate;
pub mod io;
pub mod jobs;
pub mod limits;
pub mod links;
pub mod messages;
pub mod openai;
pub mod prompts;
pub mod pystr;
pub mod pyurl;
pub mod queue_msg;
pub mod reference;
pub mod snowflake;
pub mod ssrf;
pub mod store;
pub mod store_api;
pub mod teams;
#[rustfmt::skip]
pub mod unicode_tables;
pub mod warmup;
