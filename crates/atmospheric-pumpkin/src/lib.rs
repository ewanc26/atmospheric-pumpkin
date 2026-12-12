//! Pumpkin server plugin for atmospheric-pumpkin (port stage 1B).
//!
//! A thin adapter, built as a `wasm32-wasip3` component against
//! `pumpkin-plugin-api` (WIT v0.2, pinned to the 0.3.0+26.4-26.70 tag commit): it translates Pumpkin commands and events into
//! the worker's JSON `Command` wire format and posts them to a loopback
//! `atmospheric-worker` HTTP endpoint. It holds no AT Protocol logic and no
//! account credentials; the worker remains the only process that talks to a
//! PDS, AppView or identity service. See `docs/PUMPKIN_PORT.md`.

pub mod client;
pub mod config;
pub mod plugin;

pub use client::bridge;

pumpkin_plugin_api::register_plugin!(plugin::entry::Atmospheric);
