//! The node board this firmware is built for, chosen by Cargo feature
//! (`board-proto` or `board-pcb-v1`, exactly one). Each board module exposes
//! the same API, which main.rs uses for everything that differs between
//! boards: the radio, the battery, USB power for the SI master, and the
//! status display. See docs/superpowers/specs/2026-12-06-pcb-board-support-design.md.

#[cfg(all(feature = "board-proto", feature = "board-pcb-v1"))]
compile_error!("choose exactly one board: --features board-proto OR --features board-pcb-v1");
#[cfg(not(any(feature = "board-proto", feature = "board-pcb-v1")))]
compile_error!("choose the node board: build with --features board-proto or --features board-pcb-v1");

#[cfg(feature = "board-proto")]
mod proto;
#[cfg(feature = "board-proto")]
pub use proto::*;

#[cfg(all(feature = "board-pcb-v1", not(feature = "board-proto")))]
mod pcb_v1;
#[cfg(all(feature = "board-pcb-v1", not(feature = "board-proto")))]
pub use pcb_v1::*;
