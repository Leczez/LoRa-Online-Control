//! The ESP32-S3's built-in temperature sensor, via ESP-IDF's
//! temperature_sensor driver. It measures the chip itself, which runs a few
//! degrees warmer than the air in the enclosure — good for spotting a node
//! that's overheating, not for exact readings.

use esp_idf_svc::sys::{
    esp, soc_periph_temperature_sensor_clk_src_t_TEMPERATURE_SENSOR_CLK_SRC_DEFAULT, temperature_sensor_config_t,
    temperature_sensor_enable, temperature_sensor_get_celsius, temperature_sensor_handle_t, temperature_sensor_install,
    EspError,
};

pub struct ChipTemp(temperature_sensor_handle_t);

impl ChipTemp {
    /// Installs and enables the sensor for -10..80 °C, the range the
    /// competition monitor's warnings care about.
    pub fn new() -> Result<Self, EspError> {
        let config = temperature_sensor_config_t {
            range_min: -10,
            range_max: 80,
            clk_src: soc_periph_temperature_sensor_clk_src_t_TEMPERATURE_SENSOR_CLK_SRC_DEFAULT,
            ..Default::default()
        };
        let mut handle: temperature_sensor_handle_t = core::ptr::null_mut();
        // Safety: config and handle are valid for the call; the handle is
        // kept for the life of the program (never uninstalled).
        esp!(unsafe { temperature_sensor_install(&config, &mut handle) })?;
        esp!(unsafe { temperature_sensor_enable(handle) })?;
        Ok(Self(handle))
    }

    /// Current chip temperature in whole °C, None if the read failed.
    pub fn read_c(&self) -> Option<i8> {
        let mut celsius: f32 = 0.0;
        // Safety: the handle came from a successful install/enable above.
        esp!(unsafe { temperature_sensor_get_celsius(self.0, &mut celsius) })
            .inspect_err(|e| log::warn!("chip temperature read failed: {:?}", e))
            .ok()?;
        Some(celsius.round().clamp(-128.0, 127.0) as i8)
    }
}
