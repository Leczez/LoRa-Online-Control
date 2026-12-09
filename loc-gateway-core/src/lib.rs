//! What every LoRa gateway shares — the ESP32 firmware in its gateway role
//! and `loc-gateway` on the Pi: the messages of the sync with the LoRa
//! Online Control server, the punch queue that survives a restart, and the
//! gateway's own frame decisions (ack punches, answer boot reports, beacon).
//! See docs/superpowers/specs/2026-12-09-esp32-lora-gateway-design.md.

pub mod flashlog;
pub mod frames;
pub mod gateway;
pub mod queue;
pub mod sync;
