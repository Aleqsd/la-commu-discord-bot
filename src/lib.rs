//! la-commu-discord-bot on Cloudflare Workers.
//!
//! This crate is the workers-rs glue; all behaviour lives in the `la-commu-core` crate, which has
//! no `worker` dependency and is re-exported here as `core_logic`.

pub use la_commu_core as core_logic;
