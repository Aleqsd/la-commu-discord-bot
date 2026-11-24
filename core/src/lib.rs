//! Pure logic of la-commu-discord-bot: no `worker` dependency, so everything here builds and is
//! tested natively (`cargo test --workspace`) and compiles to `wasm32-unknown-unknown`.
//!
//! Python semantics are reproduced wherever the bot's behaviour depends on them (strings, URLs,
//! HTML parsing, charsets); see the module docs for the reference versions.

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

mod bytesearch;
pub mod extract;
pub mod links;
pub mod pystr;
pub mod pyurl;
pub mod reference;
pub mod ssrf;
#[rustfmt::skip]
pub mod unicode_tables;
