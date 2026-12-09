//! What MeOS reads: the punch store (one row per punch, per competition) and
//! the two formats MeOS polls — ROC (`/roc`) and MIP (`/mip`). Moved from
//! roc-server when the services were merged into the LoRa Online Control server.

pub mod activity;
pub mod mip;
pub mod roc;
pub mod store;
