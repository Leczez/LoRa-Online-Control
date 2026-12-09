//! The Pi's wired SX127x (RFM96) over SPI as the gateway's radio — moved
//! here from loc-server, which has no radio since 0.6.0.

use anyhow::Result;

use loc_gateway_core::gateway::{GwRadio, Heard};

pub struct RadioSettings {
    pub addr: u16,
    pub freq_mhz: f64,
    pub sf: u8,
    pub bw_hz: u32,
    pub cr: u8,
    pub sync_word: u8,
    pub power: u8,
    pub reset_pin: u8,
    pub dio0_pin: Option<u8>,
}

pub fn mhz_to_hz(mhz: f64) -> Result<u32> {
    if !mhz.is_finite() || mhz <= 0.0 || mhz * 1e6 > u32::MAX as f64 {
        anyhow::bail!("invalid frequency {}MHz", mhz);
    }
    Ok((mhz * 1e6).round() as u32)
}

pub fn config(s: &RadioSettings) -> Result<sx127x::Config> {
    use sx127x::{Bandwidth, CodingRate};
    let bandwidth = Bandwidth::from_hz(s.bw_hz).ok_or_else(|| anyhow::anyhow!("unsupported bandwidth {}Hz", s.bw_hz))?;
    let coding_rate = CodingRate::from_denominator(s.cr)
        .ok_or_else(|| anyhow::anyhow!("unsupported coding rate 4/{} — use 5, 6, 7, or 8", s.cr))?;
    if !(7..=12).contains(&s.sf) {
        anyhow::bail!("unsupported spreading factor {} — use 7-12", s.sf);
    }
    Ok(sx127x::Config {
        freq_hz: mhz_to_hz(s.freq_mhz)?,
        addr: s.addr,
        spreading_factor: s.sf,
        bandwidth,
        coding_rate,
        sync_word: s.sync_word,
        preamble_len: 8,
        tx_power_dbm: s.power as i8,
        crc_on: true,
    })
}

/// The driver as the gateway's radio (a wrapper: both the trait and the
/// driver come from other crates).
pub struct Sx<D>(pub D);

impl<SPI, RESET, DELAY, DIO0> GwRadio for Sx<sx127x::Sx127xSpi<SPI, RESET, DELAY, DIO0>>
where
    SPI: embedded_hal::spi::SpiDevice,
    RESET: embedded_hal::digital::OutputPin,
    DELAY: embedded_hal::delay::DelayNs,
    DIO0: embedded_hal::digital::InputPin,
{
    fn send(&mut self, dest: u16, payload: &[u8]) -> Result<(), String> {
        sx127x::LoraRadio::send(&mut self.0, dest, payload).map_err(|e| e.to_string())
    }
    fn receive(&mut self) -> Result<Option<Heard>, String> {
        sx127x::LoraRadio::receive(&mut self.0)
            .map(|p| p.map(|p| (p.src_addr, p.rssi, p.payload.to_vec())))
            .map_err(|e| e.to_string())
    }
    fn set_tx_power(&mut self, dbm: i8) -> Result<(), String> {
        let config = sx127x::Config { tx_power_dbm: dbm, ..self.0.config().clone() };
        sx127x::LoraRadio::configure(&mut self.0, &config).map_err(|e| e.to_string())
    }
    fn check_and_recover(&mut self) -> Result<Option<String>, String> {
        match self.0.verify_config().map_err(|e| e.to_string())? {
            None => Ok(None),
            Some(mismatch) => {
                self.0.reconfigure().map_err(|e| format!("re-init after {mismatch} failed: {e}"))?;
                Ok(Some(mismatch.to_string()))
            }
        }
    }
}

struct StdDelay;
impl embedded_hal::delay::DelayNs for StdDelay {
    fn delay_ns(&mut self, ns: u32) {
        std::thread::sleep(std::time::Duration::from_nanos(ns as u64));
    }
}

#[cfg(target_os = "linux")]
mod pi {
    pub struct OutPin(pub rppal::gpio::OutputPin);
    impl embedded_hal::digital::ErrorType for OutPin {
        type Error = std::convert::Infallible;
    }
    impl embedded_hal::digital::OutputPin for OutPin {
        fn set_high(&mut self) -> Result<(), Self::Error> {
            self.0.set_high();
            Ok(())
        }
        fn set_low(&mut self) -> Result<(), Self::Error> {
            self.0.set_low();
            Ok(())
        }
    }
    /// DIO0 read as a plain GPIO instead of polling IRQ flags over SPI.
    pub struct InPin(pub rppal::gpio::InputPin);
    impl embedded_hal::digital::ErrorType for InPin {
        type Error = std::convert::Infallible;
    }
    impl embedded_hal::digital::InputPin for InPin {
        fn is_high(&mut self) -> Result<bool, Self::Error> {
            Ok(self.0.is_high())
        }
        fn is_low(&mut self) -> Result<bool, Self::Error> {
            Ok(self.0.is_low())
        }
    }
}

/// Opens SPI0 CE0 and configures the module.
#[cfg(target_os = "linux")]
pub fn open(s: &RadioSettings) -> Result<Box<dyn GwRadio>> {
    use rppal::gpio::Gpio;
    use rppal::spi::{Bus, Mode, SimpleHalSpiDevice, SlaveSelect, Spi};
    let config = config(s)?;
    let spi = Spi::new(Bus::Spi0, SlaveSelect::Ss0, 1_000_000, Mode::Mode0).map_err(|e| anyhow::anyhow!("SPI open failed: {e}"))?;
    let spi = SimpleHalSpiDevice::new(spi);
    let gpio = Gpio::new()?;
    let reset = pi::OutPin(gpio.get(s.reset_pin)?.into_output_high());
    if let Some(pin) = s.dio0_pin {
        let dio0 = pi::InPin(gpio.get(pin)?.into_input());
        let mut driver = sx127x::Sx127xSpi::new_with_dio0(spi, reset, StdDelay, dio0);
        sx127x::LoraRadio::configure(&mut driver, &config).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(Box::new(Sx(driver)))
    } else {
        let mut driver = sx127x::Sx127xSpi::new(spi, reset, StdDelay);
        sx127x::LoraRadio::configure(&mut driver, &config).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(Box::new(Sx(driver)))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mhz_to_hz_handles_decimal_mhz() {
        assert_eq!(super::mhz_to_hz(433.92).unwrap(), 433_920_000);
        assert_eq!(super::mhz_to_hz(433.0).unwrap(), 433_000_000);
        assert_eq!(super::mhz_to_hz(869.525).unwrap(), 869_525_000);
        assert!(super::mhz_to_hz(0.0).is_err());
        assert!(super::mhz_to_hz(f64::NAN).is_err());
        assert!(super::mhz_to_hz(5000.0).is_err());
    }
}
