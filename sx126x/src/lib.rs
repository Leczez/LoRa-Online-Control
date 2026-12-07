#![cfg_attr(not(test), no_std)]
//! SX1261/2/8 LoRa driver (Ai-Thinker Ra-01S on the pcb-v1 node board)
//! behind `sx127x::LoraRadio`, so esp32-node's main loop is the same for both
//! radio families.
//!
//! On-air format matches the `sx127x` driver exactly, so SX1268 nodes, SX1278
//! nodes and the base station hear each other: a 2-byte big-endian sender
//! address before every payload, explicit header, CRC on, standard IQ, the
//! same preamble, low-data-rate optimisation by the same rule
//! (`Config::low_data_rate_optimize`), and the 1-byte SX127x sync word mapped
//! to the SX126x's 2-byte register (`sync_word_regs`). Channel activity
//! detection runs before every send, as on the SX127x.
//!
//! Commands follow the SX1261/2 datasheet (rev 2.1, same command set for the
//! SX1268): every command waits for BUSY low first; replies start with a
//! status byte. Completion is polled through GetIrqStatus over SPI (DIO1 is
//! wired on the board but not needed).

use embedded_hal::{
    delay::DelayNs,
    digital::{InputPin, OutputPin},
    spi::{Operation, SpiDevice},
};
use sx127x::{Bandwidth, CodingRate, Config, LoraRadio, ReceivedPacket};

/// Largest payload (after the 2-byte sender prefix), same as `sx127x`.
pub const MAX_PAYLOAD: usize = 240;

// Opcodes (datasheet §13).
const SET_STANDBY: u8 = 0x80;
const SET_PACKET_TYPE: u8 = 0x8A;
const SET_REGULATOR_MODE: u8 = 0x96;
const SET_DIO2_AS_RF_SWITCH: u8 = 0x9D;
const CALIBRATE_IMAGE: u8 = 0x98;
const SET_RF_FREQUENCY: u8 = 0x86;
const SET_PA_CONFIG: u8 = 0x95;
const SET_TX_PARAMS: u8 = 0x8E;
const SET_MODULATION_PARAMS: u8 = 0x8B;
const SET_PACKET_PARAMS: u8 = 0x8C;
const SET_BUFFER_BASE: u8 = 0x8F;
const SET_DIO_IRQ_PARAMS: u8 = 0x08;
const CLEAR_IRQ: u8 = 0x02;
const GET_IRQ_STATUS: u8 = 0x12;
const GET_RX_BUFFER_STATUS: u8 = 0x13;
const GET_PACKET_STATUS: u8 = 0x14;
const WRITE_REGISTER: u8 = 0x0D;
const READ_REGISTER: u8 = 0x1D;
const WRITE_BUFFER: u8 = 0x0E;
const READ_BUFFER: u8 = 0x1E;
const SET_TX: u8 = 0x83;
const SET_RX: u8 = 0x82;
const SET_CAD_PARAMS: u8 = 0x88;
const SET_CAD: u8 = 0xC5;

const REG_SYNC_WORD: u16 = 0x0740;
const REG_TX_CLAMP: u16 = 0x08D8;

const IRQ_TX_DONE: u16 = 0x0001;
const IRQ_RX_DONE: u16 = 0x0002;
const IRQ_HEADER_ERR: u16 = 0x0020;
const IRQ_CRC_ERR: u16 = 0x0040;
const IRQ_CAD_DONE: u16 = 0x0080;
const IRQ_CAD_DETECTED: u16 = 0x0100;
const IRQ_TIMEOUT: u16 = 0x0200;
const IRQ_ALL: u16 = 0x03FF;

/// BUSY normally clears within microseconds; after a reset or calibration
/// within a few ms. Generous bound, polled every 10 µs.
const BUSY_POLLS: u32 = 20_000;
const BUSY_POLL_US: u32 = 10;
/// CAD/TX completion poll step.
const POLL_US: u32 = 100;

#[derive(Debug)]
pub enum Sx126xError<E> {
    Spi(E),
    /// A reset/BUSY pin operation failed.
    Pin,
    /// BUSY never went low (chip absent, unpowered or hung).
    BusyTimeout,
    /// CAD saw a transmission in progress — nothing was sent.
    ChannelBusy,
    PayloadTooLarge { len: usize, max: usize },
    /// CAD never completed.
    CadTimeout,
    /// TxDone never came.
    TxTimeout,
}

/// RF frequency register value: `freq_hz * 2^25 / 32 MHz`.
pub fn freq_word(freq_hz: u32) -> u32 {
    (((freq_hz as u64) << 25) / 32_000_000) as u32
}

/// The SX126x's 2-byte sync word for an SX127x 1-byte one: each nibble
/// followed by 4 (`0x12` → `0x14 0x24`, `0x34` → `0x34 0x44`).
pub fn sync_word_regs(sx127x_sync: u8) -> [u8; 2] {
    [(sx127x_sync & 0xF0) | 0x04, ((sx127x_sync & 0x0F) << 4) | 0x04]
}

/// Symbols one CAD listens for (`SetCadParams` cadSymbolNum 0x02).
const CAD_SYMBOLS: u64 = 4;

/// How long to wait for CadDone: the SX126x's CAD lasts about CAD_SYMBOLS +
/// ½ symbol (much longer than the SX127x's, so `Config::cad_timeout_us`
/// doesn't fit); allow twice that plus one symbol.
pub fn cad_timeout_us(config: &Config) -> u32 {
    let symbol = config.symbol_period_us();
    ((CAD_SYMBOLS * symbol + symbol / 2) * 2 + symbol) as u32
}

fn bandwidth_code(bw: Bandwidth) -> u8 {
    match bw {
        Bandwidth::Khz7_8 => 0x00,
        Bandwidth::Khz10_4 => 0x08,
        Bandwidth::Khz15_6 => 0x01,
        Bandwidth::Khz20_8 => 0x09,
        Bandwidth::Khz31_25 => 0x02,
        Bandwidth::Khz41_7 => 0x0A,
        Bandwidth::Khz62_5 => 0x03,
        Bandwidth::Khz125 => 0x04,
        Bandwidth::Khz250 => 0x05,
        Bandwidth::Khz500 => 0x06,
    }
}

fn coding_rate_code(cr: CodingRate) -> u8 {
    match cr {
        CodingRate::Cr4_5 => 0x01,
        CodingRate::Cr4_6 => 0x02,
        CodingRate::Cr4_7 => 0x03,
        CodingRate::Cr4_8 => 0x04,
    }
}

/// CalibrateImage band (datasheet §9.2.1) for the configured frequency.
fn image_band(freq_hz: u32) -> [u8; 2] {
    match freq_hz {
        0..=440_000_000 => [0x6B, 0x6F],
        440_000_001..=510_000_000 => [0x75, 0x81],
        510_000_001..=787_000_000 => [0xC1, 0xC5],
        787_000_001..=870_000_000 => [0xD7, 0xDB],
        _ => [0xE1, 0xE9],
    }
}

/// (paDutyCycle, hpMax, SetTxParams power) for an output power, from the
/// datasheet's optimal PA settings (§13.1.14): pick the smallest table row
/// that reaches the power, then lower SetTxParams by the difference (the
/// table rows are specified with power = 22).
fn pa_settings(dbm: i8) -> (u8, u8, i8) {
    let (duty, hp, row) = match dbm {
        ..=14 => (0x02, 0x02, 14),
        15..=17 => (0x02, 0x03, 17),
        18..=20 => (0x03, 0x05, 20),
        _ => (0x04, 0x07, 22),
    };
    (duty, hp, (22 - (row - dbm.min(22))).max(-9))
}

pub struct Sx126xSpi<SPI, RST, BUSY, D> {
    spi: SPI,
    reset: RST,
    busy: BUSY,
    delay: D,
    config: Config,
}

impl<SPI, RST, BUSY, D> Sx126xSpi<SPI, RST, BUSY, D>
where
    SPI: SpiDevice,
    RST: OutputPin,
    BUSY: InputPin,
    D: DelayNs,
{
    pub fn new(spi: SPI, reset: RST, busy: BUSY, delay: D) -> Self {
        Self { spi, reset, busy, delay, config: Config::default() }
    }

    fn wait_busy(&mut self) -> Result<(), Sx126xError<SPI::Error>> {
        for _ in 0..BUSY_POLLS {
            if self.busy.is_low().map_err(|_| Sx126xError::Pin)? {
                return Ok(());
            }
            self.delay.delay_us(BUSY_POLL_US);
        }
        Err(Sx126xError::BusyTimeout)
    }

    fn cmd(&mut self, bytes: &[u8]) -> Result<(), Sx126xError<SPI::Error>> {
        self.wait_busy()?;
        self.spi.write(bytes).map_err(Sx126xError::Spi)
    }

    /// Writes `header`, then reads `out` (the reply starts with a status byte).
    fn cmd_read(&mut self, header: &[u8], out: &mut [u8]) -> Result<(), Sx126xError<SPI::Error>> {
        self.wait_busy()?;
        self.spi.transaction(&mut [Operation::Write(header), Operation::Read(out)]).map_err(Sx126xError::Spi)
    }

    fn write_register(&mut self, addr: u16, value: &[u8]) -> Result<(), Sx126xError<SPI::Error>> {
        let [hi, lo] = addr.to_be_bytes();
        let mut buf = [0u8; 8];
        buf[..3].copy_from_slice(&[WRITE_REGISTER, hi, lo]);
        buf[3..3 + value.len()].copy_from_slice(value);
        self.cmd(&buf[..3 + value.len()])
    }

    fn read_register(&mut self, addr: u16) -> Result<u8, Sx126xError<SPI::Error>> {
        let [hi, lo] = addr.to_be_bytes();
        let mut out = [0u8; 2];
        self.cmd_read(&[READ_REGISTER, hi, lo], &mut out)?;
        Ok(out[1])
    }

    fn irq_status(&mut self) -> Result<u16, Sx126xError<SPI::Error>> {
        let mut out = [0u8; 3];
        self.cmd_read(&[GET_IRQ_STATUS], &mut out)?;
        Ok(u16::from_be_bytes([out[1], out[2]]))
    }

    fn clear_irq(&mut self) -> Result<(), Sx126xError<SPI::Error>> {
        let [hi, lo] = IRQ_ALL.to_be_bytes();
        self.cmd(&[CLEAR_IRQ, hi, lo])
    }

    fn packet_params(&mut self, payload_len: u8) -> Result<(), Sx126xError<SPI::Error>> {
        let [pre_hi, pre_lo] = self.config.preamble_len.to_be_bytes();
        // Explicit header, CRC per config, standard IQ.
        self.cmd(&[SET_PACKET_PARAMS, pre_hi, pre_lo, 0x00, payload_len, self.config.crc_on as u8, 0x00])
    }

    /// Back to continuous receive, ready for any packet length.
    fn start_rx(&mut self) -> Result<(), Sx126xError<SPI::Error>> {
        self.packet_params(0xFF)?;
        self.clear_irq()?;
        self.cmd(&[SET_RX, 0xFF, 0xFF, 0xFF])
    }

    /// Polls the IRQ status until one of `bits` is set; `None` on timeout.
    fn wait_irq(&mut self, bits: u16, timeout_us: u32) -> Result<Option<u16>, Sx126xError<SPI::Error>> {
        for _ in 0..=timeout_us / POLL_US {
            let irq = self.irq_status()?;
            if irq & bits != 0 {
                return Ok(Some(irq));
            }
            self.delay.delay_us(POLL_US);
        }
        Ok(None)
    }

    /// Channel activity detection; `true` = someone is transmitting.
    fn channel_busy(&mut self) -> Result<bool, Sx126xError<SPI::Error>> {
        // 4 symbols; detection peak/min per Semtech AN1200.48 for SF7-12.
        let peak = self.config.spreading_factor + 13;
        self.cmd(&[SET_CAD_PARAMS, 0x02, peak, 10, 0x00, 0x00, 0x00, 0x00])?;
        self.clear_irq()?;
        self.cmd(&[SET_CAD])?;
        match self.wait_irq(IRQ_CAD_DONE, cad_timeout_us(&self.config))? {
            Some(irq) => Ok(irq & IRQ_CAD_DETECTED != 0),
            None => Err(Sx126xError::CadTimeout),
        }
    }
}

impl<SPI, RST, BUSY, D> LoraRadio for Sx126xSpi<SPI, RST, BUSY, D>
where
    SPI: SpiDevice,
    RST: OutputPin,
    BUSY: InputPin,
    D: DelayNs,
{
    type Error = Sx126xError<SPI::Error>;

    fn configure(&mut self, config: &Config) -> Result<(), Self::Error> {
        self.config = config.clone();
        self.reset.set_low().map_err(|_| Sx126xError::Pin)?;
        self.delay.delay_ms(2);
        self.reset.set_high().map_err(|_| Sx126xError::Pin)?;
        self.delay.delay_ms(10);

        self.cmd(&[SET_STANDBY, 0x00])?; // STDBY_RC
        self.cmd(&[SET_PACKET_TYPE, 0x01])?; // LoRa
        self.cmd(&[SET_REGULATOR_MODE, 0x00])?; // LDO: works with or without the DC-DC inductor
        self.cmd(&[SET_DIO2_AS_RF_SWITCH, 0x01])?; // Ra-01S: DIO2 drives the RF switch
        let [b1, b2] = image_band(config.freq_hz);
        self.cmd(&[CALIBRATE_IMAGE, b1, b2])?;
        let [f0, f1, f2, f3] = freq_word(config.freq_hz).to_be_bytes();
        self.cmd(&[SET_RF_FREQUENCY, f0, f1, f2, f3])?;

        let (duty, hp, power) = pa_settings(config.tx_power_dbm);
        self.cmd(&[SET_PA_CONFIG, duty, hp, 0x00, 0x01])?; // deviceSel 0 = high-power PA (SX1262/8)
        self.cmd(&[SET_TX_PARAMS, power as u8, 0x04])?; // 200 µs ramp
        // Datasheet §15.2: better tolerance of antenna mismatch.
        let clamp = self.read_register(REG_TX_CLAMP)?;
        self.write_register(REG_TX_CLAMP, &[clamp | 0x1E])?;

        let ldro = config.low_data_rate_optimize() as u8;
        self.cmd(&[
            SET_MODULATION_PARAMS,
            config.spreading_factor,
            bandwidth_code(config.bandwidth),
            coding_rate_code(config.coding_rate),
            ldro,
        ])?;
        self.packet_params(0xFF)?;
        self.write_register(REG_SYNC_WORD, &sync_word_regs(config.sync_word))?;
        self.cmd(&[SET_BUFFER_BASE, 0x00, 0x00])?;
        let [m_hi, m_lo] = (IRQ_TX_DONE | IRQ_RX_DONE | IRQ_HEADER_ERR | IRQ_CRC_ERR | IRQ_CAD_DONE | IRQ_CAD_DETECTED | IRQ_TIMEOUT).to_be_bytes();
        self.cmd(&[SET_DIO_IRQ_PARAMS, m_hi, m_lo, m_hi, m_lo, 0, 0, 0, 0])?;
        self.start_rx()
    }

    fn send(&mut self, _dest: u16, payload: &[u8]) -> Result<(), Self::Error> {
        if payload.len() > MAX_PAYLOAD {
            return Err(Sx126xError::PayloadTooLarge { len: payload.len(), max: MAX_PAYLOAD });
        }
        self.cmd(&[SET_STANDBY, 0x00])?;
        if self.channel_busy()? {
            self.start_rx()?;
            return Err(Sx126xError::ChannelBusy);
        }
        let len = payload.len() + 2;
        self.packet_params(len as u8)?;
        let [a_hi, a_lo] = self.config.addr.to_be_bytes();
        let mut buf = [0u8; MAX_PAYLOAD + 4];
        buf[..4].copy_from_slice(&[WRITE_BUFFER, 0x00, a_hi, a_lo]);
        buf[4..4 + payload.len()].copy_from_slice(payload);
        self.cmd(&buf[..4 + payload.len()])?;
        self.clear_irq()?;
        self.cmd(&[SET_TX, 0x00, 0x00, 0x00])?; // no chip timeout; bounded by our poll
        let done = self.wait_irq(IRQ_TX_DONE, self.config.tx_timeout_us(len))?;
        self.start_rx()?;
        done.map(|_| ()).ok_or(Sx126xError::TxTimeout)
    }

    fn receive(&mut self) -> Result<Option<ReceivedPacket>, Self::Error> {
        let irq = self.irq_status()?;
        if irq & IRQ_RX_DONE == 0 {
            // A header error (noise) comes without RxDone while the chip
            // keeps listening; clear it, or it stays latched next to the
            // next good packet's RxDone.
            if irq & IRQ_HEADER_ERR != 0 {
                self.clear_irq()?;
            }
            return Ok(None);
        }
        self.clear_irq()?;
        // With RxDone, only the payload CRC decides; a HeaderErr here is a
        // leftover from earlier noise.
        if irq & IRQ_CRC_ERR != 0 {
            return Ok(None);
        }
        let mut status = [0u8; 3];
        self.cmd_read(&[GET_RX_BUFFER_STATUS], &mut status)?;
        let (len, start) = (status[1] as usize, status[2]);
        let mut raw = [0u8; 256];
        self.cmd_read(&[READ_BUFFER, start], &mut raw[..len + 1])?;
        let data = &raw[1..len + 1];
        let mut pkt_status = [0u8; 4];
        self.cmd_read(&[GET_PACKET_STATUS], &mut pkt_status)?;
        if data.len() < 2 {
            return Ok(None);
        }
        let mut payload = heapless::Vec::new();
        payload.extend_from_slice(&data[2..data.len().min(2 + 240)]).ok();
        Ok(Some(ReceivedPacket {
            src_addr: u16::from_be_bytes([data[0], data[1]]),
            rssi: Some(-(pkt_status[1] as i16) / 2),
            payload,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::convert::Infallible;
    use embedded_hal::spi::{ErrorType, Operation, SpiDevice};
    use std::collections::{HashMap, VecDeque};
    use std::vec::Vec as StdVec;
    use sx127x::{Bandwidth, Config, LoraRadio};

    /// Records every command (the bytes written) and answers reads from a
    /// per-opcode script; unscripted reads return zeros.
    #[derive(Default)]
    struct FakeSpi {
        written: StdVec<StdVec<u8>>,
        replies: HashMap<u8, VecDeque<StdVec<u8>>>,
    }
    impl FakeSpi {
        fn reply(&mut self, opcode: u8, bytes: &[u8]) {
            self.replies.entry(opcode).or_default().push_back(bytes.to_vec());
        }
    }
    impl ErrorType for FakeSpi {
        type Error = Infallible;
    }
    impl SpiDevice for FakeSpi {
        fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), Infallible> {
            let mut cmd = StdVec::new();
            for op in ops.iter_mut() {
                match op {
                    Operation::Write(w) => cmd.extend_from_slice(w),
                    Operation::Read(r) => {
                        let reply = self.replies.get_mut(&cmd[0]).and_then(|q| q.pop_front()).unwrap_or_default();
                        for (i, b) in r.iter_mut().enumerate() {
                            *b = reply.get(i).copied().unwrap_or(0);
                        }
                    }
                    Operation::Transfer(r, w) => {
                        cmd.extend_from_slice(w);
                        r.fill(0);
                    }
                    Operation::TransferInPlace(b) => cmd.extend_from_slice(b),
                    Operation::DelayNs(_) => {}
                }
            }
            self.written.push(cmd);
            Ok(())
        }
    }

    struct Pin(bool);
    impl embedded_hal::digital::ErrorType for Pin {
        type Error = Infallible;
    }
    impl embedded_hal::digital::OutputPin for Pin {
        fn set_low(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
        fn set_high(&mut self) -> Result<(), Infallible> {
            Ok(())
        }
    }
    impl embedded_hal::digital::InputPin for Pin {
        fn is_high(&mut self) -> Result<bool, Infallible> {
            Ok(self.0)
        }
        fn is_low(&mut self) -> Result<bool, Infallible> {
            Ok(!self.0)
        }
    }
    struct NoDelay;
    impl embedded_hal::delay::DelayNs for NoDelay {
        fn delay_ns(&mut self, _ns: u32) {}
    }

    fn radio(spi: FakeSpi, busy: bool) -> Sx126xSpi<FakeSpi, Pin, Pin, NoDelay> {
        Sx126xSpi::new(spi, Pin(false), Pin(busy), NoDelay)
    }
    fn deployed() -> Config {
        Config { addr: 10, spreading_factor: 11, ..Config::default() }
    }
    /// Position of the first command starting with `prefix`, after `from`.
    fn find(w: &[StdVec<u8>], prefix: &[u8], from: usize) -> usize {
        from + w[from..].iter().position(|c| c.starts_with(prefix)).unwrap_or_else(|| panic!("no command {prefix:02x?} after #{from} in {w:02x?}"))
    }

    #[test]
    fn sync_word_mapping() {
        assert_eq!(sync_word_regs(0x12), [0x14, 0x24]);
        assert_eq!(sync_word_regs(0x34), [0x34, 0x44]);
    }

    #[test]
    fn ldro_rule_matches_sx127x() {
        let c = |sf, bandwidth| Config { spreading_factor: sf, bandwidth, ..Config::default() }.low_data_rate_optimize();
        assert!(c(11, Bandwidth::Khz125) && c(12, Bandwidth::Khz125));
        assert!(!c(10, Bandwidth::Khz125) && !c(11, Bandwidth::Khz250) && !c(7, Bandwidth::Khz125));
    }

    #[test]
    fn frequency_word() {
        assert_eq!(freq_word(433_920_000), 0x1B1E_B851);
    }

    #[test]
    fn configure_command_bytes() {
        let mut r = radio(FakeSpi::default(), false);
        let cfg = deployed();
        r.configure(&cfg).unwrap();
        let w = &r.spi.written;
        let [pre_hi, pre_lo] = cfg.preamble_len.to_be_bytes();
        let mut at = 0;
        for cmd in [
            &[0x80, 0x00][..],
            &[0x8A, 0x01],
            &[0x9D, 0x01],
            &[0x98, 0x6B, 0x6F],
            &[0x86, 0x1B, 0x1E, 0xB8, 0x51],
            &[0x8B, 11, 0x04, 0x01, 0x01],
            &[0x8C, pre_hi, pre_lo, 0x00, 0xFF, 0x01, 0x00],
            &[0x0D, 0x07, 0x40, 0x14, 0x24],
            &[0x8F, 0x00, 0x00],
        ] {
            at = find(w, cmd, at);
            assert_eq!(w[at], cmd, "command {cmd:02x?} has extra bytes");
        }
        // Ends in continuous receive.
        assert_eq!(w.last().unwrap(), &[0x82, 0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn send_frames_address_prefix() {
        let mut spi = FakeSpi::default();
        spi.reply(0x12, &[0x00, 0x00, 0x80]); // GetIrqStatus: CadDone, no CadDetected
        spi.reply(0x12, &[0x00, 0x00, 0x01]); // then TxDone
        let mut r = radio(spi, false);
        r.configure(&deployed()).unwrap();
        let before = r.spi.written.len();
        r.send(1, b"hi").unwrap();
        let w = &r.spi.written[before..];
        let wb = find(w, &[0x0E], 0);
        assert_eq!(w[wb], [0x0E, 0x00, 0x00, 0x0A, b'h', b'i']);
        find(w, &[0x83], wb);
        let len = find(w, &[0x8C], 0);
        assert_eq!(w[len][4], 4, "payload length = 2-byte prefix + 2");
    }

    #[test]
    fn send_refuses_busy_channel() {
        let mut spi = FakeSpi::default();
        spi.reply(0x12, &[0x00, 0x01, 0x80]); // CadDone | CadDetected
        let mut r = radio(spi, false);
        r.configure(&deployed()).unwrap();
        let before = r.spi.written.len();
        assert!(matches!(r.send(1, b"hi"), Err(Sx126xError::ChannelBusy)));
        assert!(!r.spi.written[before..].iter().any(|c| c[0] == 0x0E), "nothing written to the buffer");
    }

    #[test]
    fn send_rejects_oversize() {
        let mut r = radio(FakeSpi::default(), false);
        r.configure(&deployed()).unwrap();
        assert!(matches!(r.send(1, &[0; 241]), Err(Sx126xError::PayloadTooLarge { len: 241, max: 240 })));
    }

    #[test]
    fn receive_splits_source_and_rssi() {
        let mut spi = FakeSpi::default();
        spi.reply(0x12, &[0x00, 0x00, 0x02]); // RxDone
        spi.reply(0x13, &[0x00, 5, 0]); // status, len 5, start 0
        spi.reply(0x1E, &[0x00, 0x00, 0x0C, 1, 2, 3]); // status, then the buffer
        spi.reply(0x14, &[0x00, 170, 0, 0]); // status, RssiPkt 170 → -85 dBm
        let mut r = radio(spi, false);
        let p = r.receive().unwrap().unwrap();
        assert_eq!((p.src_addr, p.rssi, &p.payload[..]), (12, Some(-85), &[1u8, 2, 3][..]));
    }

    #[test]
    fn receive_drops_crc_error() {
        let mut spi = FakeSpi::default();
        spi.reply(0x12, &[0x00, 0x00, 0x42]); // RxDone | CrcErr
        let mut r = radio(spi, false);
        assert!(r.receive().unwrap().is_none());
        assert!(r.spi.written.iter().any(|c| c[0] == 0x02), "IRQ cleared");
    }

    #[test]
    fn nothing_received_is_none() {
        let mut r = radio(FakeSpi::default(), false);
        assert!(r.receive().unwrap().is_none());
    }

    #[test]
    fn cad_wait_covers_a_real_sx126x_cad() {
        // A 4-symbol CAD takes about 4.5 symbols on the SX126x.
        for sf in 7..=12u8 {
            let cfg = Config { spreading_factor: sf, ..Config::default() };
            let cad_us = cfg.symbol_period_us() * 9 / 2;
            assert!(cad_timeout_us(&cfg) as u64 >= 2 * cad_us, "SF{sf}: {} < 2 × {cad_us}", cad_timeout_us(&cfg));
        }
    }

    #[test]
    fn send_waits_for_a_slow_cad_at_sf11() {
        let mut spi = FakeSpi::default();
        // CadDone only after ~75 ms of 100 µs polls (4.5 symbols at SF11).
        for _ in 0..760 {
            spi.reply(0x12, &[0x00, 0x00, 0x00]);
        }
        spi.reply(0x12, &[0x00, 0x00, 0x80]);
        spi.reply(0x12, &[0x00, 0x00, 0x01]);
        let mut r = radio(spi, false);
        r.configure(&deployed()).unwrap();
        r.send(1, b"hi").unwrap();
    }

    #[test]
    fn header_error_alone_is_cleared() {
        let mut spi = FakeSpi::default();
        spi.reply(0x12, &[0x00, 0x00, 0x20]); // HeaderErr without RxDone (noise)
        let mut r = radio(spi, false);
        assert!(r.receive().unwrap().is_none());
        assert!(r.spi.written.iter().any(|c| c[0] == 0x02), "HeaderErr must be cleared, or it spoils the next packet");
    }

    #[test]
    fn stale_header_error_does_not_drop_a_good_packet() {
        let mut spi = FakeSpi::default();
        spi.reply(0x12, &[0x00, 0x00, 0x22]); // RxDone | a latched HeaderErr, CRC fine
        spi.reply(0x13, &[0x00, 3, 0]);
        spi.reply(0x1E, &[0x00, 0x00, 0x0C, 7]);
        spi.reply(0x14, &[0x00, 160, 0, 0]);
        let mut r = radio(spi, false);
        let p = r.receive().unwrap().expect("the packet is good");
        assert_eq!((p.src_addr, &p.payload[..]), (12, &[7u8][..]));
    }

    #[test]
    fn busy_timeout() {
        let mut r = radio(FakeSpi::default(), true);
        assert!(matches!(r.configure(&deployed()), Err(Sx126xError::BusyTimeout)));
    }
}
