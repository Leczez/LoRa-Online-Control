use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "lora-server", about = "LoRa daemon: radio I/O, SportIdent reading, punch buffering")]
pub struct Args {
    /// RESET GPIO pin for the SPI radio (BCM, Raspberry Pi only)
    #[arg(long, env = "LOC_RESET_PIN", default_value_t = 25)]
    pub reset_pin: u8,

    /// Optional DIO0 GPIO pin (BCM, Raspberry Pi only). When set, TX/CAD
    /// completion is detected by polling this pin directly instead of
    /// IRQ_FLAGS over SPI — cheaper per check, since it's a plain GPIO read
    /// rather than an SPI transaction. Requires physically wiring the
    /// module's DIO0 pin to this GPIO; omit to keep polling over SPI as
    /// before (no extra wiring needed).
    #[arg(long, env = "LOC_DIO0_PIN")]
    pub dio0_pin: Option<u8>,

    /// LoRa spreading factor for the SPI radio (7-12). Defaults to 11 — see
    /// docs/protocols/lora_online_control_protocol.md's "RF Parameters"
    /// section for the range-vs-airtime tradeoff behind this choice
    /// (SF11@125kHz over the extreme SF12/7.8kHz, and well past SF7's short
    /// range). LowDataRateOptimize is computed automatically from SF+BW, no
    /// separate setting needed. Commissioning-time only, like sync word and
    /// frequency — not remotely changeable, since a bad value here can leave
    /// a node unable to hear its own "undo" command.
    #[arg(long, env = "LOC_SF", default_value_t = 12)]
    pub sf: u8,

    /// LoRa bandwidth in Hz for the SPI radio (e.g. 125000)
    #[arg(long, env = "LOC_BW_HZ", default_value_t = 125_000)]
    pub bw_hz: u32,

    /// LoRa coding rate denominator for the SPI radio (5-8, meaning 4/5..4/8)
    #[arg(long, env = "LOC_CR", default_value_t = 5)]
    pub cr: u8,

    /// LoRa sync word for the SPI radio (decimal; default 18 = 0x12) — this
    /// is now the *only* guard against accidental cross-talk with another
    /// event running this same open-source firmware nearby (a plaintext
    /// "network ID" prefix used to do this at the application layer, on
    /// every single frame; removed since the sync word already does the
    /// same job for free at the radio's own hardware level — a mismatched
    /// sync word is rejected during preamble detection, before the chip
    /// even demodulates the payload). Every node and base station in one
    /// deployment must use the same value, and — since 0x12 is a very
    /// commonly used default across LoRa projects generally, not unique to
    /// this one — **change this to something else for a real deployment**,
    /// not just when you happen to notice interference. Not a security
    /// mechanism either way, just collision avoidance.
    #[arg(long, env = "LOC_SYNC_WORD", default_value_t = 18)]
    pub sync_word: u8,

    /// Frequency in MHz, decimals allowed (410-493 or 850-930). Default
    /// 433.92 sits mid-band in the EU 433.05-434.79MHz SRD band, so a
    /// 125kHz-wide signal stays inside it (433.0 straddled the lower edge).
    #[arg(long, env = "LOC_FREQ", default_value_t = 433.92)]
    pub freq: f64,

    /// Node address (0-65535)
    #[arg(long, env = "LOC_ADDR", default_value_t = 0)]
    pub addr: u16,

    /// TX power in dBm (2-20; the driver clamps to that range). Default 10
    /// is the EU limit (10mW ERP) for the 433.05-434.79MHz band — with an
    /// antenna gain above 0dBd, lower this to stay legal.
    #[arg(long, env = "LOC_POWER", default_value_t = 10)]
    pub power: u8,

    /// Heartbeat interval in seconds (0 to disable)
    #[arg(long, env = "LOC_HEARTBEAT_INTERVAL", default_value_t = 60)]
    pub heartbeat_interval: u64,

    /// Address:port of the web server: the Radio, MeOS and Monitor pages,
    /// their API, /roc and /mip for MeOS, and node firmware updates. 8080
    /// is the port MeOS used for roc-server.
    #[arg(long, env = "LOC_LISTEN", default_value = "0.0.0.0:8080")]
    pub listen: String,

    /// The same web server on the 0.4.x lora-server port too, for lora-tui
    /// and nodes not updated yet (their firmware update address is built
    /// in with :8082). Empty = off.
    #[arg(long, env = "LOC_LEGACY_LISTEN", default_value = "0.0.0.0:8082")]
    pub legacy_listen: String,

    /// The database (SQLite): every punch, where MeOS reads it, and the
    /// settings saved from the pages.
    #[arg(long, env = "LOC_DB", default_value = "/var/lib/lora-online-control/loc.db")]
    pub db: String,

    /// roc-server's 0.4.x database, imported once on the first start
    /// (import.rs); the container mounts its volume here read-only.
    #[arg(long, env = "LOC_ROC_IMPORT_DB", default_value = "/var/lib/roc-server-import/punches.db")]
    pub roc_import_db: String,

    /// lora-server's 0.4.x punch buffer, imported the same way.
    #[arg(long, env = "LOC_LORA_IMPORT_DB", default_value = "/var/lib/lora-server/punches.db")]
    pub lora_import_db: String,

    /// The current competition's ID — mandatory. Punches are stored under
    /// it and MeOS only gets punches of the ID it asks with. Only the
    /// starting value: one saved from a page wins (settings.rs).
    #[arg(long, env = "LOC_COMPETITION_ID")]
    pub competition_id: String,

    /// Initial expected node addresses ("10,11,12") — only used until a
    /// list is saved from the web page, which then wins (see settings.rs).
    #[arg(long, env = "LOC_EXPECTED_NODES", default_value = "")]
    pub expected_nodes: String,

    /// Initial test card number — only used until one is saved from the
    /// web page. Without one, test punches are refused.
    #[arg(long, env = "LOC_TEST_CARD_ID")]
    pub test_card_id: Option<u32>,

    /// Seconds between BEACON broadcasts that let nodes see they reach this
    /// base station (shown on a node's display); 0 = no beacon.
    #[arg(long, env = "LOC_BEACON_INTERVAL", default_value_t = 60)]
    pub beacon_interval: u64,

    /// Where the esp32-node firmware build for OTA updates is published
    /// (esp32-node.bin + esp32-node.version, put there by deploy.py).
    #[arg(long, env = "LOC_FIRMWARE_DIR", default_value = "/var/lib/lora-online-control/firmware")]
    pub firmware_dir: String,

    #[command(flatten)]
    pub monitor: MonitorArgs,
}

/// Limits for the Monitor's warnings and alarms (monitor_rules::rules).
#[derive(clap::Args, Debug, Clone)]
pub struct MonitorArgs {
    #[arg(long, env = "LOC_MONITOR_NODE_WARN_SECS", default_value_t = 150)]
    pub node_warn_secs: u64,
    #[arg(long, env = "LOC_MONITOR_NODE_ALARM_SECS", default_value_t = 300)]
    pub node_alarm_secs: u64,
    #[arg(long, env = "LOC_MONITOR_NEVER_HEARD_GRACE_SECS", default_value_t = 300)]
    pub never_heard_grace_secs: u64,
    #[arg(long, env = "LOC_MONITOR_MEOS_POLL_WARN_SECS", default_value_t = 45)]
    pub meos_poll_warn_secs: u64,
    #[arg(long, env = "LOC_MONITOR_MEOS_POLL_ALARM_SECS", default_value_t = 120)]
    pub meos_poll_alarm_secs: u64,
    #[arg(long, env = "LOC_MONITOR_REJECT_WINDOW_SECS", default_value_t = 120)]
    pub reject_window_secs: u64,
    #[arg(long, env = "LOC_MONITOR_UNFETCHED_WARN_SECS", default_value_t = 30)]
    pub unfetched_warn_secs: u64,
    #[arg(long, env = "LOC_MONITOR_UNFETCHED_ALARM_SECS", default_value_t = 90)]
    pub unfetched_alarm_secs: u64,
    #[arg(long, env = "LOC_MONITOR_BASE_TEMP_WARN_C", default_value_t = 75.0)]
    pub base_temp_warn_c: f64,
    #[arg(long, env = "LOC_MONITOR_BASE_TEMP_ALARM_C", default_value_t = 82.0)]
    pub base_temp_alarm_c: f64,
    #[arg(long, env = "LOC_MONITOR_CHIP_TEMP_WARN_C", default_value_t = 70)]
    pub chip_temp_warn_c: i64,
    #[arg(long, env = "LOC_MONITOR_CHIP_TEMP_ALARM_C", default_value_t = 80)]
    pub chip_temp_alarm_c: i64,
    #[arg(long, env = "LOC_MONITOR_BATTERY_TEMP_WARN_C", default_value_t = 45)]
    pub battery_temp_warn_c: i64,
    #[arg(long, env = "LOC_MONITOR_BATTERY_TEMP_ALARM_C", default_value_t = 55)]
    pub battery_temp_alarm_c: i64,
}

impl MonitorArgs {
    pub fn thresholds(&self) -> monitor_rules::rules::Thresholds {
        monitor_rules::rules::Thresholds {
            node_warn: self.node_warn_secs,
            node_alarm: self.node_alarm_secs,
            never_heard_grace: self.never_heard_grace_secs,
            meos_poll_warn: self.meos_poll_warn_secs,
            meos_poll_alarm: self.meos_poll_alarm_secs,
            reject_window: self.reject_window_secs,
            unfetched_warn: self.unfetched_warn_secs,
            unfetched_alarm: self.unfetched_alarm_secs,
            base_temp_warn: self.base_temp_warn_c,
            base_temp_alarm: self.base_temp_alarm_c,
            chip_temp_warn: self.chip_temp_warn_c,
            chip_temp_alarm: self.chip_temp_alarm_c,
            battery_temp_warn: self.battery_temp_warn_c,
            battery_temp_alarm: self.battery_temp_alarm_c,
            ..Default::default()
        }
    }
}
