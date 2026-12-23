//! Lexis core logic — the Rust port of the TypeScript `lexis` Twitch chat bot.
//!
//! Modules are ported from `~/lexis/src/` in dependency order (see
//! `~/lexis/rust/MAP.md`). Bridgeable units are proven in their rust-anything
//! crates first; non-bridgeable units (stateful classes, the logger) and
//! network units are ported here and verified with tests / live runs.

pub mod auth;
pub mod autonomy;
pub mod chat_activity;
pub mod command;
pub mod config;
pub mod eventsub;
pub mod gateway;
pub mod helix;
pub mod js;
pub mod llm;
pub mod logger;
pub mod memory_long_term;
pub mod memory_short_term;
pub mod paths;
pub mod peerbus;
pub mod prompts;
pub mod rate_limiter;
pub mod response;
