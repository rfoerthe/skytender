//! Shared Skytender types.
//!
//! This crate holds everything both the agent and the server need to
//! understand: the config schema (pushed by the server since phase 2),
//! events (buffered in the agent, pulled by the server) and status structs.

pub mod api;
pub mod config;
pub mod cron;
pub mod event;
pub mod status;
pub mod window;

pub use window::TimeWindow;

/// Version of the agent or server (from Cargo).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
