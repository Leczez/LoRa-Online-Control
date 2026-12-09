//! Prototype node: diymore ESP32-S3-Zero (ESP32-S3FH4R2) + Adafruit RFM96
//! (SX1278) — wiring in docs/devices/esp32-s3/diymore_esp32-s3_mini_dev_board/wiring.md.
//! Behaviour is exactly what main.rs did before the board split.

use embedded_hal::spi::MODE_0;
use esp_idf_hal::delay::Delay;
use esp_idf_hal::gpio::{Gpio9, Output, PinDriver, Pins};
use esp_idf_hal::i2c::I2C0;
use esp_idf_hal::adc::ADC1;
use esp_idf_hal::prelude::*;
use esp_idf_hal::spi::{config::Config as SpiConfig, SpiDeviceDriver, SpiDriver, SpiDriverConfig, SPI2};
use sx127x::Sx127xSpi;

use crate::battery::BatteryMonitor;
use crate::node_status::StatusView;

pub const NAME: &str = "proto";
/// `board=` in the CFG reply.
pub const ID: u64 = 1;

pub type Radio = Sx127xSpi<SpiDeviceDriver<'static, SpiDriver<'static>>, PinDriver<'static, Gpio9, Output>, Delay>;

pub struct Battery(BatteryMonitor<'static>);

impl Battery {
    /// ((percent, mV), battery °C) — the prototype has no battery sensor
    /// beyond the (floating) ADC pin, and no temperature.
    pub fn read(&mut self) -> (Option<(u8, u16)>, Option<i8>) {
        let reading = self.0.read().inspect_err(|e| log::warn!("battery read failed ({:?})", e)).ok();
        (reading, None)
    }
}

/// The prototype's USB port gets its 5 V straight from the board.
pub struct UsbPower;

impl UsbPower {
    /// `true` = go USB host for the SI master (always, on this board).
    #[cfg_attr(feature = "debug-console", allow(dead_code))]
    pub fn host_power_on(&mut self) -> bool {
        true
    }
    /// The prototype can't detect or switch off an overcurrent.
    pub fn overcurrent(&mut self) -> bool {
        false
    }
}

/// No display on the prototype.
pub struct Display;

impl Display {
    pub fn show(&mut self, _status: &StatusView) {}
    pub fn show_lines(&mut self, _lines: [String; 5]) {}
}

pub struct Hardware {
    pub radio: Radio,
    pub battery: Battery,
    pub usb: UsbPower,
    pub display: Display,
}

pub fn take(spi2: SPI2, adc1: ADC1, _i2c0: I2C0, pins: Pins) -> anyhow::Result<Hardware> {
    // DIO0 (GPIO7) is physically wired but deliberately unused — TX/CAD
    // completion is detected via SPI IRQ_FLAGS polling (see main.rs's top
    // doc comment), matching lora-server's own default.
    let spi_driver = SpiDriver::new(spi2, pins.gpio12, pins.gpio11, Some(pins.gpio13), &SpiDriverConfig::new())?;
    let spi = SpiDeviceDriver::new(
        spi_driver,
        Some(pins.gpio10),
        &SpiConfig::new().baudrate(4.MHz().into()).data_mode(MODE_0),
    )?;
    let reset = PinDriver::output(pins.gpio9)?;
    let radio = Sx127xSpi::new(spi, reset, Delay::new_default());
    // GPIO4: placeholder battery-sense pin, see battery.rs and the wiring doc.
    let battery = Battery(BatteryMonitor::new(adc1, pins.gpio4)?);
    Ok(Hardware { radio, battery, usb: UsbPower, display: Display })
}

/// Logs the radio chip's identity (RegVersion 0x12 on every SX127x).
pub fn radio_identify(radio: &mut Radio) {
    match radio.chip_version() {
        Ok(v) => log::info!("sx127x chip version register: {:#04x} (expect 0x12)", v),
        Err(e) => log::warn!("sx127x chip version read failed: {:?}", e),
    }
}

/// Periodic self-check: `Ok(Some(reason))` = the chip lost its settings.
pub fn radio_check(radio: &mut Radio) -> Result<Option<String>, String> {
    radio.verify_config().map(|m| m.map(|m| m.to_string())).map_err(|e| format!("{:?}", e))
}
