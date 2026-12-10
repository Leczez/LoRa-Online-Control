//! The LoRa Online Control relay: remote LoRa gateways sync to it over the
//! internet, the local server pulls from it. It stores punches durably
//! (SQLite) and forwards; no pages, no node logic. The competition ID is the
//! key and the namespace. See docs/superpowers/specs/2026-12-10-loc-relay-design.md.

pub mod args;
pub mod relay;
pub mod store;
pub mod web;

pub const VERSION: &str = concat!(env!("SEMVER"), "+", env!("GIT_SHA"));
