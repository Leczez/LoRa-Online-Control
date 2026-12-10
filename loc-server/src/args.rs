use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "loc-server", about = "LoRa Online Control server: the radio, the punches MeOS reads, and the pages")]
pub struct Args {
    /// Node address (0-65535)
    #[arg(long, env = "LOC_ADDR", default_value_t = 0)]
    pub addr: u16,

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
    #[arg(long, env = "LOC_DB", default_value = "/var/lib/loc-server/loc.db")]
    pub db: String,

    /// roc-server's 0.4.x database, imported once on the first start
    /// (import.rs); the container mounts its volume here read-only.
    #[arg(long, env = "LOC_ROC_IMPORT_DB", default_value = "/var/lib/roc-server-import/punches.db")]
    pub roc_import_db: String,

    /// lora-server's 0.4.x punch buffer, imported the same way.
    #[arg(long, env = "LOC_LORA_IMPORT_DB", default_value = "/var/lib/lora-server/punches.db")]
    pub lora_import_db: String,

    /// The relay on the VPS (loc-relay), e.g. https://relay.example.org:
    /// remote gateways sync to it and this server pulls their punches. The
    /// relay key is the current competition ID. Empty = no relay.
    #[arg(long, env = "LOC_RELAY_URL", default_value = "")]
    pub relay_url: String,

    /// The current competition's ID — mandatory. Punches are stored under
    /// it and MeOS only gets punches of the ID it asks with. Only the
    /// starting value: one saved from a page wins (settings.rs).
    #[arg(long, env = "LOC_COMPETITION_ID")]
    pub competition_id: String,

    /// The key every LoRa gateway sends with its sync (`X-Gateway-Key`).
    /// Mandatory: deploy.py generates it and gives the Pi gateway the same.
    #[arg(long, env = "LOC_GATEWAY_KEY", default_value = "")]
    pub gateway_key: String,

    /// Initial expected node addresses ("10,11,12") — only used until a
    /// list is saved from the web page, which then wins (see settings.rs).
    #[arg(long, env = "LOC_EXPECTED_NODES", default_value = "")]
    pub expected_nodes: String,

    /// Initial test card number — only used until one is saved from the
    /// web page. Without one, test punches are refused.
    #[arg(long, env = "LOC_TEST_CARD_ID")]
    pub test_card_id: Option<u32>,

    /// Where the esp32-node firmware build for OTA updates is published
    /// (esp32-node.bin + esp32-node.version, put there by deploy.py).
    #[arg(long, env = "LOC_FIRMWARE_DIR", default_value = "/var/lib/loc-server/firmware")]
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
