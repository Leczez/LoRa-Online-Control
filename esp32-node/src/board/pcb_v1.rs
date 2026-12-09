//! pcb-v1 node board (schematics/lora-esp32-s3-node): ESP32-S3-WROOM-1-N8R2,
//! Ai-Thinker Ra-01S (SX1268), USB-C with switched SI-master power
//! (TPS2051C), MAX17048 fuel gauge + TMP1075 on the power module over I2C,
//! optional Qwiic SSD1306 OLED. Pin map and rules:
//! docs/devices/esp32-s3/pcb-v1.md. Written against the schematic and
//! datasheets — first hardware test pending.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use embedded_graphics::mono_font::{ascii::FONT_6X10, MonoTextStyle};
use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::text::{Baseline, Text};
use embedded_hal::i2c::I2c;
use embedded_hal::spi::MODE_0;
use embedded_hal_bus::i2c::MutexDevice;
use esp_idf_hal::adc::ADC1;
use esp_idf_hal::delay::Delay;
use esp_idf_hal::gpio::{Gpio14, Gpio4, Gpio5, Gpio6, Gpio9, Input, Output, PinDriver, Pins};
use esp_idf_hal::i2c::{config::Config as I2cConfig, I2cDriver, I2C0};
use esp_idf_hal::prelude::*;
use esp_idf_hal::spi::{config::Config as SpiConfig, SpiDeviceDriver, SpiDriver, SpiDriverConfig, SPI2};
use ssd1306::mode::BufferedGraphicsMode;
use ssd1306::prelude::*;
use ssd1306::{I2CDisplayInterface, Ssd1306};
use sx126x::Sx126xSpi;

use crate::node_status::{self, StatusView, UsbRole};

pub const NAME: &str = "pcb-v1";
/// `board=` in the CFG reply.
pub const ID: u64 = 2;

pub type Radio = Sx126xSpi<
    SpiDeviceDriver<'static, SpiDriver<'static>>,
    PinDriver<'static, Gpio9, Output>,
    PinDriver<'static, Gpio14, Input>,
    Delay,
>;

type Bus = MutexDevice<'static, I2cDriver<'static>>;

const MAX17048: u8 = 0x36;
const MAX17048_VCELL: u8 = 0x02;
const MAX17048_SOC: u8 = 0x04;
const TMP1075: u8 = 0x48;
const TMP1075_TEMP: u8 = 0x00;

fn read_u16(bus: &mut Bus, addr: u8, reg: u8) -> Option<u16> {
    let mut buf = [0u8; 2];
    bus.write_read(addr, &[reg], &mut buf).ok()?;
    Some(u16::from_be_bytes(buf))
}

/// The power module's MAX17048 and TMP1075. Without the I2C cable (or the
/// power module) every read fails and the battery is reported as unknown.
pub struct Battery {
    bus: Bus,
}

impl Battery {
    /// ((percent, mV), battery °C).
    pub fn read(&mut self) -> (Option<(u8, u16)>, Option<i8>) {
        let soc = read_u16(&mut self.bus, MAX17048, MAX17048_SOC);
        let vcell = read_u16(&mut self.bus, MAX17048, MAX17048_VCELL);
        let battery = soc.zip(vcell).map(|(s, v)| (node_status::max17048_soc_pct(s), node_status::max17048_vcell_mv(v)));
        let temp = read_u16(&mut self.bus, TMP1075, TMP1075_TEMP).map(node_status::tmp1075_c);
        (battery, temp)
    }
}

/// How long an overcurrent shutdown lasts before one retry.
const OVERCURRENT_RETRY: Duration = Duration::from_secs(60);

/// SI-master power: VBUS_DET (IO4) = USB VBUS present, VBUS_EN (IO5) = the
/// TPS2051C switch feeding VBUS (active high), VBUS_FLT (IO6) = overcurrent
/// (active low, pulled up).
pub struct UsbPower {
    vbus_det: PinDriver<'static, Gpio4, Input>,
    vbus_en: PinDriver<'static, Gpio5, Output>,
    vbus_flt: PinDriver<'static, Gpio6, Input>,
    powering: bool,
    tripped_at: Option<Instant>,
}

impl UsbPower {
    /// Decides once, at boot, before anything drives VBUS: a PC already
    /// supplying VBUS means stay a USB device and never switch VBUS on
    /// (`false`); otherwise switch the SI master's power on (`true`).
    #[cfg_attr(feature = "debug-console", allow(dead_code))]
    pub fn host_power_on(&mut self) -> bool {
        // Sample VBUS_DET for VBUS_DEBOUNCE_MS (stopping early once it's
        // low) so leftover charge after a warm restart isn't taken for a PC.
        const STEP_MS: u64 = 100;
        let mut samples = Vec::new();
        for _ in 0..node_status::VBUS_DEBOUNCE_MS / STEP_MS {
            let high = self.vbus_det.is_high();
            samples.push(high);
            if !high {
                break;
            }
            std::thread::sleep(Duration::from_millis(STEP_MS));
        }
        match node_status::usb_role_from_samples(&samples) {
            UsbRole::Device => false,
            UsbRole::Host => {
                let _ = self.vbus_en.set_high();
                self.powering = true;
                true
            }
        }
    }

    /// `true` once when an overcurrent just switched the power off; after
    /// OVERCURRENT_RETRY the power is tried once more.
    pub fn overcurrent(&mut self) -> bool {
        if self.powering && self.vbus_flt.is_low() {
            let _ = self.vbus_en.set_low();
            self.powering = false;
            self.tripped_at = Some(Instant::now());
            return true;
        }
        if let Some(at) = self.tripped_at {
            if at.elapsed() >= OVERCURRENT_RETRY {
                if node_status::may_retry_vbus(self.vbus_det.is_high()) {
                    self.tripped_at = None;
                    let _ = self.vbus_en.set_high();
                    self.powering = true;
                    log::warn!("SI master USB power: retrying after overcurrent");
                } else {
                    // A PC is on USB now: keep ours off, check again later.
                    self.tripped_at = Some(Instant::now());
                    log::warn!("SI master USB power stays off: VBUS present (a PC?)");
                }
            }
        }
        false
    }
}

type Oled = Ssd1306<I2CInterface<Bus>, DisplaySize128x64, BufferedGraphicsMode<DisplaySize128x64>>;

/// The Qwiic OLED, if one answered at boot.
pub struct Display {
    oled: Option<Oled>,
    shown: Option<[String; 5]>,
}

impl Display {
    /// Redraws only when a line changed.
    pub fn show(&mut self, status: &StatusView) {
        self.show_lines(node_status::oled_lines(status));
    }

    /// Redraws only when a line changed.
    pub fn show_lines(&mut self, lines: [String; 5]) {
        let Some(oled) = self.oled.as_mut() else { return };
        if self.shown.as_ref() == Some(&lines) {
            return;
        }
        oled.clear_buffer();
        let style = MonoTextStyle::new(&FONT_6X10, BinaryColor::On);
        for (i, line) in lines.iter().enumerate() {
            let _ = Text::with_baseline(line, Point::new(0, 2 + 12 * i as i32), style, Baseline::Top).draw(oled);
        }
        match oled.flush() {
            Ok(()) => self.shown = Some(lines),
            Err(e) => log::warn!("OLED write failed: {:?}", e),
        }
    }
}

pub struct Hardware {
    pub radio: Radio,
    pub battery: Battery,
    pub usb: UsbPower,
    pub display: Display,
}

pub fn take(spi2: SPI2, _adc1: ADC1, i2c0: I2C0, pins: Pins) -> anyhow::Result<Hardware> {
    // VBUS_EN first and low: nothing may drive USB VBUS before
    // host_power_on() has checked for a PC.
    let mut vbus_en = PinDriver::output(pins.gpio5)?;
    vbus_en.set_low()?;
    let usb = UsbPower {
        vbus_det: PinDriver::input(pins.gpio4)?,
        vbus_en,
        vbus_flt: PinDriver::input(pins.gpio6)?,
        powering: false,
        tripped_at: None,
    };

    let spi_driver = SpiDriver::new(spi2, pins.gpio12, pins.gpio11, Some(pins.gpio13), &SpiDriverConfig::new())?;
    let spi = SpiDeviceDriver::new(
        spi_driver,
        Some(pins.gpio10),
        &SpiConfig::new().baudrate(4.MHz().into()).data_mode(MODE_0),
    )?;
    let radio = Sx126xSpi::new(spi, PinDriver::output(pins.gpio9)?, PinDriver::input(pins.gpio14)?, Delay::new_default());

    // One I2C bus (SDA 8, SCL 18, 100 kHz) for the gauge, sensor and OLED;
    // it lives as long as the program, hence the leak.
    let i2c = I2cDriver::new(i2c0, pins.gpio8, pins.gpio18, &I2cConfig::new().baudrate(100.kHz().into()))?;
    let bus: &'static Mutex<I2cDriver<'static>> = Box::leak(Box::new(Mutex::new(i2c)));

    let mut oled = Ssd1306::new(I2CDisplayInterface::new(MutexDevice::new(bus)), DisplaySize128x64, DisplayRotation::Rotate0)
        .into_buffered_graphics_mode();
    let oled = match oled.init() {
        Ok(()) => {
            log::info!("OLED found at 0x3C");
            Some(oled)
        }
        Err(_) => {
            log::info!("no OLED on the Qwiic connector");
            None
        }
    };

    Ok(Hardware {
        radio,
        battery: Battery { bus: MutexDevice::new(bus) },
        usb,
        display: Display { oled, shown: None },
    })
}

/// The SX1268 has no fixed version register worth logging.
pub fn radio_identify(_radio: &mut Radio) {
    log::info!("radio: SX1268 (Ra-01S)");
}

/// No register self-check for the SX1268 yet: send failures still trigger
/// a reset + reconfigure through main.rs's recover_radio.
pub fn radio_check(_radio: &mut Radio) -> Result<Option<String>, String> {
    Ok(None)
}
