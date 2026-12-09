//! Bluetooth LE setup for the first two minutes after every start, while
//! the device works normally: the setup page (setup-page/) reads the
//! settings JSON and writes new settings, which are validated, saved and
//! applied by a restart. No PIN — being there at power-on is the protection.
//! UUIDs and the write protocol: docs/superpowers/plans/2026-12-09-lora-gateways.md.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use esp32_nimble::{uuid128, BLEAdvertisementData, BLEDevice, NimbleProperties};
use esp_idf_svc::nvs::{EspNvs, NvsDefault};

use crate::ble_chunks::{Assembler, Step};
use crate::settings::{Role, Settings};

/// How long Bluetooth stays open after a start.
pub const WINDOW: Duration = Duration::from_secs(120);

/// The read value: the settings (secrets hidden) plus the firmware version.
fn readable(settings: &Settings, version: &str) -> String {
    let mut v: serde_json::Value = serde_json::from_str(&settings.to_json(true)).unwrap_or_default();
    v["version"] = version.into();
    v.to_string()
}

pub fn start(settings: Settings, nvs: Arc<Mutex<EspNvs<NvsDefault>>>, version: &'static str) {
    let role = match settings.role {
        Role::Node => "node",
        Role::Gateway => "gateway",
    };
    let name = format!("LOC {role} {}", settings.addr);
    let device = BLEDevice::take();
    if let Err(e) = BLEDevice::set_device_name(&name) {
        log::warn!("Bluetooth name not set: {e:?}");
    }
    let server = device.get_server();
    server.advertise_on_disconnect(true);
    let service = server.create_service(uuid128!("6e1a0001-5d2b-4c8e-9b3a-7f4e2c1d0a00"));
    let settings_ch = service
        .lock()
        .create_characteristic(uuid128!("6e1a0001-5d2b-4c8e-9b3a-7f4e2c1d0a01"), NimbleProperties::READ | NimbleProperties::WRITE);
    let result_ch = service
        .lock()
        .create_characteristic(uuid128!("6e1a0001-5d2b-4c8e-9b3a-7f4e2c1d0a02"), NimbleProperties::READ | NimbleProperties::NOTIFY);
    let json = readable(&settings, version);
    if json.len() > 512 {
        log::warn!("settings JSON is {} bytes, more than a Bluetooth attribute holds (512)", json.len());
    }
    settings_ch.lock().set_value(json.as_bytes());

    // A half-sent document must not survive a disconnect and be glued onto the
    // next session's first write.
    let assembler = Arc::new(Mutex::new(Assembler::default()));
    let on_disconnect = Arc::clone(&assembler);
    server.on_disconnect(move |_, _| *on_disconnect.lock().unwrap() = Assembler::default());
    let result = Arc::clone(&result_ch);
    settings_ch.lock().on_write(move |args| {
        let reply = match assembler.lock().unwrap().push(args.recv_data()) {
            Step::More => return,
            Step::TooLong => r#"["settings too long"]"#.to_string(),
            Step::Bad => r#"["settings aren't text"]"#.to_string(),
            Step::Commit(doc) => match settings.apply_json(&doc) {
                Err(errors) => serde_json::to_string(&errors).unwrap_or_default(),
                Ok(new) => match crate::settings_store::save(&mut nvs.lock().unwrap(), &new) {
                    Ok(()) => {
                        log::warn!("settings saved over Bluetooth; restarting");
                        std::thread::spawn(|| {
                            std::thread::sleep(Duration::from_secs(1));
                            esp_idf_hal::reset::restart();
                        });
                        "ok".to_string()
                    }
                    Err(e) => serde_json::to_string(&[format!("couldn't save: {e}")]).unwrap_or_default(),
                },
            },
        };
        result.lock().set_value(reply.as_bytes()).notify();
    });

    let advertising = device.get_advertising();
    let advertised = advertising.lock().set_data(
        BLEAdvertisementData::new().name(&name).add_service_uuid(uuid128!("6e1a0001-5d2b-4c8e-9b3a-7f4e2c1d0a00")),
    );
    match advertised.and_then(|_| advertising.lock().start()) {
        Ok(()) => log::info!("Bluetooth setup open for {} s as {name:?}", WINDOW.as_secs()),
        Err(e) => {
            log::warn!("Bluetooth setup didn't start: {e:?}");
            return;
        }
    }
    std::thread::spawn(|| {
        std::thread::sleep(WINDOW);
        let _ = BLEDevice::take().get_advertising().lock().stop();
        match BLEDevice::deinit() {
            Ok(()) => log::info!("Bluetooth setup closed"),
            Err(e) => log::warn!("Bluetooth didn't shut down: {e:?}"),
        }
    });
}
