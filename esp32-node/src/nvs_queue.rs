//! The gateway's punch queue in NVS (packed by queue_blob.rs), rewritten on
//! every change so a power cut loses no acked punch.

use std::sync::{Arc, Mutex};

use esp_idf_svc::nvs::{EspNvs, NvsDefault};
use loc_gateway_core::queue::{QueueStore, Saved};

/// NVS is 24 KB and a rewrite briefly needs room for two copies: ~28 bytes
/// a punch keeps 200 well inside it. Full = the gateway stops acking (the
/// nodes keep their punches) until the server takes some.
pub const CAPACITY: usize = 200;
const KEY: &str = "gwqueue";

pub struct NvsStore {
    pub nvs: Arc<Mutex<EspNvs<NvsDefault>>>,
}

impl QueueStore for NvsStore {
    fn load(&mut self) -> Saved {
        let mut buf = vec![0u8; 16 * 1024];
        let nvs = self.nvs.lock().unwrap();
        match nvs.get_blob(KEY, &mut buf) {
            Ok(Some(blob)) => crate::queue_blob::unpack(blob).unwrap_or_else(|| {
                log::error!("gateway queue in NVS unreadable, starting empty");
                Saved::default()
            }),
            _ => Saved::default(),
        }
    }

    fn save(&mut self, saved: &Saved) -> Result<(), String> {
        self.nvs.lock().unwrap().set_blob(KEY, &crate::queue_blob::pack(saved)).map_err(|e| format!("{e:?}"))
    }
}
