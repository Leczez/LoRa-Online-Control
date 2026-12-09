//! A Raspberry Pi with its wired SX127x radio as a LoRa gateway: it acks
//! its nodes' punches, keeps them (SQLite) until the LoRa Online Control
//! server has stored them, relays everything else, transmits the server's
//! commands and sends the beacon. Same behaviour as the ESP32 gateway; the
//! shared logic is loc-gateway-core.

pub mod gateway;
pub mod radio;
pub mod store;

pub const VERSION: &str = concat!(env!("SEMVER"), "+", env!("GIT_SHA"));
